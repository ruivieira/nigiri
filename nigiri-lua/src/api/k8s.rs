//! `nigiri.k8s`: generic Kubernetes API primitives for plugins, backed by the
//! `kube` client.

use std::error::Error as StdError;
use std::fmt::Debug;
use std::sync::Arc;

use futures::stream::BoxStream;
use futures::{AsyncBufRead, AsyncBufReadExt, StreamExt};
use json_patch::Patch as JsonPatch;
use k8s_openapi::api::core::v1::Pod;
use kube::api::{
    Api, ApiResource, DeleteParams, DynamicObject, GetParams, ListParams, LogParams, Patch,
    PatchParams, PostParams, PropagationPolicy, WatchEvent, WatchParams,
};
use kube::config::{KubeConfigOptions, Kubeconfig};
use kube::core::{GroupVersionKind, Status};
use kube::discovery::{Discovery, Scope};
use kube::{Client as KubeClient, Config, Error as KubeError};
use mlua::{Lua, Result as LuaResult, Table, UserDataRef, Value as LuaValue};
use nigiri_lua_macro::{lua_class, lua_fn, lua_table};
use serde::Serialize;
use serde_json::Value as JsonValue;
use tokio::sync::Mutex as AsyncMutex;

use crate::api::util::convert::{
    TableExt, json_to_lua_exact, lua_to_json, reject_unknown_fields, required,
};
use crate::api::util::pair::{Pair, err_pair, try_pair};
use crate::plugin_permissions::{Permission, PluginPermissions, PluginReach, require};

type DiscoveryCache = Arc<AsyncMutex<Option<Arc<Discovery>>>>;
type WatchStream = BoxStream<'static, Result<WatchEvent<DynamicObject>, KubeError>>;

const DEFAULT_FIELD_MANAGER: &str = "nigiri";
const ALL_NAMESPACES: &str = "*";
const SUBRESOURCE_STATUS: &str = "status";
const SCOPE_NAMESPACED: &str = "namespaced";
const SCOPE_CLUSTER: &str = "cluster";
const PATCH_MERGE: &str = "merge";
const PATCH_STRATEGIC: &str = "strategic";
const PATCH_JSON: &str = "json";
const PROPAGATION_BACKGROUND: &str = "Background";
const PROPAGATION_FOREGROUND: &str = "Foreground";
const PROPAGATION_ORPHAN: &str = "Orphan";
const DEFAULT_WATCH_RESOURCE_VERSION: &str = "0";
const WATCH_CLOSED_ERR: &str = "watch is closed";
const LOG_STREAM_CLOSED_ERR: &str = "log stream is closed";
const PATCH_CONTENT_OBJECT_ERR: &str = "patch must be an object for merge or strategic patches";
const CLIENT_OPTIONS: [&str; 4] = ["kubeconfig", "context", "namespace", "field_manager"];
const RESOURCE_FIELDS: [&str; 5] = ["apiVersion", "kind", "namespace", "plural", "scope"];
const GET_OPTIONS: [&str; 2] = ["resource_version", "subresource"];
const LIST_OPTIONS: [&str; 5] = [
    "labels",
    "fields",
    "limit",
    "continue_token",
    "resource_version",
];
const CREATE_OPTIONS: [&str; 1] = ["dry_run"];
const REPLACE_OPTIONS: [&str; 2] = ["dry_run", "subresource"];
const PATCH_OPTIONS: [&str; 4] = ["type", "dry_run", "field_manager", "subresource"];
const APPLY_OPTIONS: [&str; 3] = ["force", "dry_run", "field_manager"];
const DELETE_OPTIONS: [&str; 4] = [
    "dry_run",
    "grace_period_seconds",
    "propagation_policy",
    "ignore_not_found",
];
const WATCH_OPTIONS: [&str; 4] = ["labels", "fields", "resource_version", "timeout_seconds"];
const LOG_OPTIONS: [&str; 8] = [
    "namespace",
    "container",
    "follow",
    "previous",
    "timestamps",
    "tail_lines",
    "since_seconds",
    "limit_bytes",
];

struct ClientOpts {
    kubeconfig: Option<String>,
    context: Option<String>,
    namespace: Option<String>,
    field_manager: String,
}

struct ResourceDesc {
    api_version: String,
    gvk: GroupVersionKind,
    namespace: Option<String>,
    explicit: Option<(String, Scope)>,
}

struct ParsedObject {
    desc: ResourceDesc,
    name: String,
    json: JsonValue,
}

struct ResolvedResource {
    resource: ApiResource,
    scope: Scope,
}

struct PreparedObject {
    api: Api<DynamicObject>,
    name: String,
    json: JsonValue,
}

struct ClientSnapshot {
    client: KubeClient,
    namespace: String,
    field_manager: String,
    discovery: DiscoveryCache,
}

struct GetOpts {
    resource_version: Option<String>,
    status_subresource: bool,
}

struct ListOpts {
    labels: Option<String>,
    fields: Option<String>,
    limit: Option<u32>,
    continue_token: Option<String>,
    resource_version: Option<String>,
}

struct ObjectOpts {
    dry_run: bool,
    status_subresource: bool,
}

struct PatchOpts {
    kind: PatchKind,
    dry_run: bool,
    field_manager: Option<String>,
    status_subresource: bool,
}

#[derive(Clone, Copy)]
enum PatchKind {
    Merge,
    Strategic,
    Json,
}

struct ApplyOpts {
    force: bool,
    dry_run: bool,
    field_manager: Option<String>,
}

struct DeleteOpts {
    dry_run: bool,
    grace_period_seconds: Option<u32>,
    propagation_policy: Option<PropagationPolicy>,
    ignore_not_found: bool,
}

struct WatchOpts {
    labels: Option<String>,
    fields: Option<String>,
    resource_version: String,
    timeout_seconds: Option<u32>,
}

struct LogOpts {
    namespace: Option<String>,
    container: Option<String>,
    follow: bool,
    previous: bool,
    timestamps: bool,
    tail_lines: Option<i64>,
    since_seconds: Option<i64>,
    limit_bytes: Option<i64>,
}

pub(crate) struct Client {
    client: KubeClient,
    namespace: String,
    field_manager: String,
    perms: PluginPermissions,
    discovery: DiscoveryCache,
}

impl Client {
    fn snapshot(&self) -> ClientSnapshot {
        ClientSnapshot {
            client: self.client.clone(),
            namespace: self.namespace.clone(),
            field_manager: self.field_manager.clone(),
            discovery: Arc::clone(&self.discovery),
        }
    }
}

/// A watch stream returned by `nigiri.k8s.Client:watch`.
///
/// The server can end a watch at any time, for example on timeout or log
/// compaction. The caller re-watches with the last seen `metadata.resourceVersion`
/// of its objects. Cancelling a Lua task drops the in-flight request, and
/// dropping the handle on garbage collection drops the stream.
pub(crate) struct Watch {
    inner: Arc<AsyncMutex<Option<WatchStream>>>,
    perms: PluginPermissions,
}

/// A pod log stream returned by `nigiri.k8s.Client:logs`.
///
/// Dropping the handle on garbage collection drops the reader. A cancelled
/// Lua task drops the in-flight read.
pub(crate) struct LogStream {
    inner: Arc<AsyncMutex<Option<Box<dyn AsyncBufRead + Unpin + Send>>>>,
    perms: PluginPermissions,
}

fn error_chain(error: &dyn StdError) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        message.push_str(": ");
        message.push_str(&error.to_string());
        source = error.source();
    }
    message
}

fn format_status(status: &Status) -> String {
    let reason = if status.reason.is_empty() {
        "Error"
    } else {
        status.reason.as_str()
    };
    if status.message.is_empty() {
        format!("{reason} (code {})", status.code)
    } else {
        format!("{reason} (code {}): {}", status.code, status.message)
    }
}

fn format_kube_error(error: &KubeError) -> String {
    match error {
        KubeError::Api(status) => format_status(status),
        other => error_chain(other),
    }
}

fn to_lua(lua: &Lua, value: &impl Serialize) -> LuaResult<LuaValue> {
    let json = serde_json::to_value(value)
        .map_err(|error| mlua::Error::runtime(format!("nigiri.k8s: {error}")))?;
    json_to_lua_exact(lua, &json)
}

fn parse_client_opts(opts: Option<&Table>) -> LuaResult<ClientOpts> {
    let mut out = ClientOpts {
        kubeconfig: None,
        context: None,
        namespace: None,
        field_manager: DEFAULT_FIELD_MANAGER.to_owned(),
    };
    let Some(opts) = opts else {
        return Ok(out);
    };
    reject_unknown_fields(opts, &CLIENT_OPTIONS, "nigiri.k8s.client")?;
    out.kubeconfig = opts.opt::<String>("kubeconfig")?;
    out.context = opts.opt::<String>("context")?;
    out.namespace = parse_namespace(opts.opt::<String>("namespace")?, false, "nigiri.k8s.client")?;
    if let Some(field_manager) = opts.opt::<String>("field_manager")? {
        if field_manager.is_empty() {
            return Err(mlua::Error::runtime(
                "nigiri.k8s.client: field_manager must not be empty",
            ));
        }
        out.field_manager = field_manager;
    }
    Ok(out)
}

async fn build_config(opts: &ClientOpts) -> Result<Config, String> {
    let options = KubeConfigOptions {
        context: opts.context.clone(),
        ..KubeConfigOptions::default()
    };
    if let Some(path) = &opts.kubeconfig {
        let kubeconfig = Kubeconfig::read_from(path).map_err(|error| error_chain(&error))?;
        Config::from_custom_kubeconfig(kubeconfig, &options)
            .await
            .map_err(|error| error_chain(&error))
    } else if opts.context.is_some() {
        let kubeconfig = Kubeconfig::read().map_err(|error| error_chain(&error))?;
        Config::from_custom_kubeconfig(kubeconfig, &options)
            .await
            .map_err(|error| error_chain(&error))
    } else {
        Config::infer().await.map_err(|error| error_chain(&error))
    }
}

/// Create a Kubernetes client. Requires `k8s`.
///
/// The client resolves credentials like `kubectl`: a kubeconfig file, the
/// `KUBECONFIG` and `~/.kube/config` files, or an in-cluster service account.
/// Exec credential plugins in the kubeconfig run as helper processes without
/// needing the `run` permission, because `k8s` covers cluster credentials.
///
/// {opts} fields:
///   `kubeconfig` (string) Path to a kubeconfig file. Omitted uses the standard
///     `KUBECONFIG` and `~/.kube/config` resolution, including in-cluster auth.
///   `context` (string) Context name to select.
///   `namespace` (string) Default namespace for calls that omit one. Defaults
///     to the context namespace, or `"default"` when the config has none.
///   `field_manager` (string) Default field manager for apply and patch calls
///     (default `"nigiri"`).
///
/// @param opts table? Options (see above).
/// @return (nigiri.k8s.Client?, string?) The client, or nil plus an error string.
/// @example
/// local client, err = nigiri.k8s.client({ context = "staging" })
/// if not client then return nil, err end
/// local deploy, err = client:get({ apiVersion = "apps/v1", kind = "Deployment" }, "web")
#[lua_fn(guard = K8s)]
async fn client(
    _lua: Lua,
    #[ctx] reach: PluginReach,
    opts: Option<Table>,
) -> LuaResult<Pair<Client>> {
    let parsed = parse_client_opts(opts.as_ref())?;
    drop(opts);
    let perms = reach.permissions().clone();
    let config = try_pair!(build_config(&parsed).await);
    let namespace = parsed
        .namespace
        .clone()
        .unwrap_or_else(|| config.default_namespace.clone());
    let kube_client =
        try_pair!(KubeClient::try_from(config).map_err(|error| format_kube_error(&error)));
    Ok((
        Some(Client {
            client: kube_client,
            namespace,
            field_manager: parsed.field_manager,
            perms,
            discovery: Arc::new(AsyncMutex::new(None)),
        }),
        None,
    ))
}

fn parse_namespace(
    namespace: Option<String>,
    allow_all: bool,
    context: &str,
) -> LuaResult<Option<String>> {
    match namespace {
        None => Ok(None),
        Some(namespace) if namespace.is_empty() => Err(mlua::Error::runtime(format!(
            "{context}: namespace must not be empty"
        ))),
        Some(namespace) if namespace == ALL_NAMESPACES && !allow_all => Err(mlua::Error::runtime(
            format!("{context}: namespace \"*\" is only valid for list and watch"),
        )),
        Some(namespace) => Ok(Some(namespace)),
    }
}

fn parse_api_version(api_version: &str, context: &str) -> LuaResult<(String, String)> {
    if api_version.is_empty() {
        return Err(mlua::Error::runtime(format!(
            "{context}: apiVersion must not be empty"
        )));
    }
    match api_version.split_once('/') {
        Some((group, version)) => {
            if group.is_empty() || version.is_empty() || version.contains('/') {
                return Err(mlua::Error::runtime(format!(
                    "{context}: invalid apiVersion {api_version:?}"
                )));
            }
            Ok((group.to_owned(), version.to_owned()))
        }
        None => Ok((String::new(), api_version.to_owned())),
    }
}

fn parse_scope(value: &str, context: &str) -> LuaResult<Scope> {
    match value {
        SCOPE_NAMESPACED => Ok(Scope::Namespaced),
        SCOPE_CLUSTER => Ok(Scope::Cluster),
        other => Err(mlua::Error::runtime(format!(
            "{context}: invalid scope {other:?}; expected \"namespaced\" or \"cluster\""
        ))),
    }
}

fn parse_resource(
    table: &Table,
    allow_all_namespaces: bool,
    context: &str,
) -> LuaResult<ResourceDesc> {
    reject_unknown_fields(table, &RESOURCE_FIELDS, context)?;
    let api_version: String = required(table, context, "apiVersion")?;
    let kind: String = required(table, context, "kind")?;
    if kind.is_empty() {
        return Err(mlua::Error::runtime(format!(
            "{context}: kind must not be empty"
        )));
    }
    let (group, version) = parse_api_version(&api_version, context)?;
    let namespace = parse_namespace(
        table.opt::<String>("namespace")?,
        allow_all_namespaces,
        context,
    )?;
    let plural = table.opt::<String>("plural")?;
    let scope = table.opt::<String>("scope")?;
    let explicit = match (plural, scope) {
        (None, None) => None,
        (Some(plural), Some(scope)) => {
            if plural.is_empty() {
                return Err(mlua::Error::runtime(format!(
                    "{context}: plural must not be empty"
                )));
            }
            Some((plural, parse_scope(&scope, context)?))
        }
        _ => {
            return Err(mlua::Error::runtime(format!(
                "{context}: plural and scope must be given together"
            )));
        }
    };
    Ok(ResourceDesc {
        api_version,
        gvk: GroupVersionKind::gvk(&group, &version, &kind),
        namespace,
        explicit,
    })
}

fn parse_object(lua: &Lua, table: &Table, context: &str) -> LuaResult<ParsedObject> {
    let json = lua_to_json(lua, &LuaValue::Table(table.clone()))?;
    let object = json.as_object().ok_or_else(|| {
        mlua::Error::runtime(format!("{context}: resource object must be a table"))
    })?;
    let api_version = object
        .get("apiVersion")
        .and_then(JsonValue::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            mlua::Error::runtime(format!("{context}: object needs a string apiVersion"))
        })?
        .to_owned();
    let kind = object
        .get("kind")
        .and_then(JsonValue::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| mlua::Error::runtime(format!("{context}: object needs a string kind")))?
        .to_owned();
    let (group, version) = parse_api_version(&api_version, context)?;
    let metadata = object
        .get("metadata")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| mlua::Error::runtime(format!("{context}: object needs metadata")))?;
    let name = metadata
        .get("name")
        .and_then(JsonValue::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| mlua::Error::runtime(format!("{context}: object needs metadata.name")))?
        .to_owned();
    let namespace = match metadata.get("namespace") {
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::String(namespace)) => {
            parse_namespace(Some(namespace.clone()), false, context)?
        }
        Some(_) => {
            return Err(mlua::Error::runtime(format!(
                "{context}: metadata.namespace must be a string"
            )));
        }
    };
    Ok(ParsedObject {
        desc: ResourceDesc {
            api_version,
            gvk: GroupVersionKind::gvk(&group, &version, &kind),
            namespace,
            explicit: None,
        },
        name,
        json,
    })
}

async fn load_discovery(client: &KubeClient) -> Result<Discovery, String> {
    match Discovery::new(client.clone()).run_aggregated().await {
        Ok(discovery) => Ok(discovery),
        Err(_) => Discovery::new(client.clone())
            .run()
            .await
            .map_err(|error| format_kube_error(&error)),
    }
}

async fn cached_discovery(
    client: &KubeClient,
    cache: &DiscoveryCache,
) -> Result<Arc<Discovery>, String> {
    if let Some(discovery) = cache.lock().await.clone() {
        return Ok(discovery);
    }
    let discovery = Arc::new(load_discovery(client).await?);
    *cache.lock().await = Some(Arc::clone(&discovery));
    Ok(discovery)
}

async fn resolve_resource(
    client: &KubeClient,
    cache: &DiscoveryCache,
    desc: &ResourceDesc,
) -> Result<ResolvedResource, String> {
    if let Some((plural, scope)) = &desc.explicit {
        return Ok(ResolvedResource {
            resource: ApiResource::from_gvk_with_plural(&desc.gvk, plural),
            scope: scope.clone(),
        });
    }
    let cached = cached_discovery(client, cache).await?;
    if let Some((resource, caps)) = cached.resolve_gvk(&desc.gvk) {
        return Ok(ResolvedResource {
            resource,
            scope: caps.scope,
        });
    }
    let fresh = Arc::new(load_discovery(client).await?);
    let found = fresh
        .resolve_gvk(&desc.gvk)
        .map(|(resource, caps)| ResolvedResource {
            resource,
            scope: caps.scope,
        });
    *cache.lock().await = Some(fresh);
    found.ok_or_else(|| {
        format!(
            "unknown resource apiVersion={:?} kind={:?}",
            desc.api_version, desc.gvk.kind
        )
    })
}

fn build_api(
    client: &KubeClient,
    resolved: &ResolvedResource,
    namespace: Option<&str>,
    default_namespace: &str,
) -> Api<DynamicObject> {
    let api = Api::dynamic(client.clone(), &resolved.resource, &resolved.scope);
    if resolved.scope != Scope::Namespaced {
        return api;
    }
    match namespace {
        Some(ALL_NAMESPACES) => api,
        Some(namespace) => api.constrain(namespace),
        None => api.constrain(default_namespace),
    }
}

async fn prepare_object(
    client: &KubeClient,
    cache: &DiscoveryCache,
    default_namespace: &str,
    mut parsed: ParsedObject,
) -> Result<PreparedObject, String> {
    let resolved = resolve_resource(client, cache, &parsed.desc).await?;
    let mut namespace = None;
    if resolved.scope == Scope::Namespaced {
        let effective = parsed
            .desc
            .namespace
            .clone()
            .unwrap_or_else(|| default_namespace.to_owned());
        if parsed.desc.namespace.is_none()
            && let Some(metadata) = parsed
                .json
                .get_mut("metadata")
                .and_then(JsonValue::as_object_mut)
        {
            metadata.insert("namespace".to_owned(), JsonValue::String(effective.clone()));
        }
        namespace = Some(effective);
    }
    let api = build_api(client, &resolved, namespace.as_deref(), default_namespace);
    Ok(PreparedObject {
        api,
        name: parsed.name,
        json: parsed.json,
    })
}

fn parse_subresource(opts: &Table, context: &str) -> LuaResult<bool> {
    match opts.opt::<String>("subresource")? {
        None => Ok(false),
        Some(value) if value == SUBRESOURCE_STATUS => Ok(true),
        Some(other) => Err(mlua::Error::runtime(format!(
            "{context}: unsupported subresource {other:?}"
        ))),
    }
}

fn parse_get_opts(opts: Option<&Table>) -> LuaResult<GetOpts> {
    let mut out = GetOpts {
        resource_version: None,
        status_subresource: false,
    };
    let Some(opts) = opts else {
        return Ok(out);
    };
    reject_unknown_fields(opts, &GET_OPTIONS, "nigiri.k8s.Client:get")?;
    out.resource_version = opts.opt::<String>("resource_version")?;
    out.status_subresource = parse_subresource(opts, "nigiri.k8s.Client:get")?;
    if out.status_subresource && out.resource_version.is_some() {
        return Err(mlua::Error::runtime(
            "nigiri.k8s.Client:get: resource_version is not supported with subresource \"status\"",
        ));
    }
    Ok(out)
}

fn parse_list_opts(opts: Option<&Table>) -> LuaResult<ListOpts> {
    let mut out = ListOpts {
        labels: None,
        fields: None,
        limit: None,
        continue_token: None,
        resource_version: None,
    };
    let Some(opts) = opts else {
        return Ok(out);
    };
    reject_unknown_fields(opts, &LIST_OPTIONS, "nigiri.k8s.Client:list")?;
    out.labels = opts.opt::<String>("labels")?;
    out.fields = opts.opt::<String>("fields")?;
    out.limit = opts.opt::<u32>("limit")?;
    out.continue_token = opts.opt::<String>("continue_token")?;
    out.resource_version = opts.opt::<String>("resource_version")?;
    Ok(out)
}

fn parse_object_opts(
    opts: Option<&Table>,
    allowed: &[&str],
    with_subresource: bool,
    context: &str,
) -> LuaResult<ObjectOpts> {
    let mut out = ObjectOpts {
        dry_run: false,
        status_subresource: false,
    };
    let Some(opts) = opts else {
        return Ok(out);
    };
    reject_unknown_fields(opts, allowed, context)?;
    out.dry_run = opts.opt::<bool>("dry_run")?.unwrap_or(false);
    if with_subresource {
        out.status_subresource = parse_subresource(opts, context)?;
    }
    Ok(out)
}

fn parse_patch_opts(opts: Option<&Table>) -> LuaResult<PatchOpts> {
    let mut out = PatchOpts {
        kind: PatchKind::Merge,
        dry_run: false,
        field_manager: None,
        status_subresource: false,
    };
    let Some(opts) = opts else {
        return Ok(out);
    };
    reject_unknown_fields(opts, &PATCH_OPTIONS, "nigiri.k8s.Client:patch")?;
    if let Some(kind) = opts.opt::<String>("type")? {
        out.kind = match kind.as_str() {
            PATCH_MERGE => PatchKind::Merge,
            PATCH_STRATEGIC => PatchKind::Strategic,
            PATCH_JSON => PatchKind::Json,
            other => {
                return Err(mlua::Error::runtime(format!(
                    "nigiri.k8s.Client:patch: invalid type {other:?}; expected \"merge\", \"strategic\" or \"json\""
                )));
            }
        };
    }
    out.dry_run = opts.opt::<bool>("dry_run")?.unwrap_or(false);
    out.field_manager = parse_field_manager(opts)?;
    out.status_subresource = parse_subresource(opts, "nigiri.k8s.Client:patch")?;
    Ok(out)
}

fn parse_field_manager(opts: &Table) -> LuaResult<Option<String>> {
    match opts.opt::<String>("field_manager")? {
        None => Ok(None),
        Some(value) if value.is_empty() => Err(mlua::Error::runtime(
            "nigiri.k8s: field_manager must not be empty",
        )),
        Some(value) => Ok(Some(value)),
    }
}

fn parse_apply_opts(opts: Option<&Table>) -> LuaResult<ApplyOpts> {
    let mut out = ApplyOpts {
        force: false,
        dry_run: false,
        field_manager: None,
    };
    let Some(opts) = opts else {
        return Ok(out);
    };
    reject_unknown_fields(opts, &APPLY_OPTIONS, "nigiri.k8s.Client:apply")?;
    out.force = opts.opt::<bool>("force")?.unwrap_or(false);
    out.dry_run = opts.opt::<bool>("dry_run")?.unwrap_or(false);
    out.field_manager = parse_field_manager(opts)?;
    Ok(out)
}

fn parse_delete_opts(opts: Option<&Table>) -> LuaResult<DeleteOpts> {
    let mut out = DeleteOpts {
        dry_run: false,
        grace_period_seconds: None,
        propagation_policy: None,
        ignore_not_found: false,
    };
    let Some(opts) = opts else {
        return Ok(out);
    };
    reject_unknown_fields(opts, &DELETE_OPTIONS, "nigiri.k8s.Client:delete")?;
    out.dry_run = opts.opt::<bool>("dry_run")?.unwrap_or(false);
    if let Some(seconds) = opts.opt::<i64>("grace_period_seconds")? {
        out.grace_period_seconds = Some(u32::try_from(seconds).map_err(|_| {
            mlua::Error::runtime(
                "nigiri.k8s.Client:delete: grace_period_seconds must be a non-negative 32-bit integer",
            )
        })?);
    }
    if let Some(policy) = opts.opt::<String>("propagation_policy")? {
        out.propagation_policy = Some(match policy.as_str() {
            PROPAGATION_BACKGROUND => PropagationPolicy::Background,
            PROPAGATION_FOREGROUND => PropagationPolicy::Foreground,
            PROPAGATION_ORPHAN => PropagationPolicy::Orphan,
            other => {
                return Err(mlua::Error::runtime(format!(
                    "nigiri.k8s.Client:delete: invalid propagation_policy {other:?}; expected \"Background\", \"Foreground\" or \"Orphan\""
                )));
            }
        });
    }
    out.ignore_not_found = opts.opt::<bool>("ignore_not_found")?.unwrap_or(false);
    Ok(out)
}

fn parse_watch_opts(opts: Option<&Table>) -> LuaResult<WatchOpts> {
    let mut out = WatchOpts {
        labels: None,
        fields: None,
        resource_version: DEFAULT_WATCH_RESOURCE_VERSION.to_owned(),
        timeout_seconds: None,
    };
    let Some(opts) = opts else {
        return Ok(out);
    };
    reject_unknown_fields(opts, &WATCH_OPTIONS, "nigiri.k8s.Client:watch")?;
    out.labels = opts.opt::<String>("labels")?;
    out.fields = opts.opt::<String>("fields")?;
    if let Some(version) = opts.opt::<String>("resource_version")? {
        out.resource_version = version;
    }
    out.timeout_seconds = opts.opt::<u32>("timeout_seconds")?;
    Ok(out)
}

fn parse_log_opts(opts: Option<&Table>) -> LuaResult<LogOpts> {
    let mut out = LogOpts {
        namespace: None,
        container: None,
        follow: false,
        previous: false,
        timestamps: false,
        tail_lines: None,
        since_seconds: None,
        limit_bytes: None,
    };
    let Some(opts) = opts else {
        return Ok(out);
    };
    reject_unknown_fields(opts, &LOG_OPTIONS, "nigiri.k8s.Client:logs")?;
    out.namespace = parse_namespace(
        opts.opt::<String>("namespace")?,
        false,
        "nigiri.k8s.Client:logs",
    )?;
    out.container = opts.opt::<String>("container")?;
    out.follow = opts.opt::<bool>("follow")?.unwrap_or(false);
    out.previous = opts.opt::<bool>("previous")?.unwrap_or(false);
    out.timestamps = opts.opt::<bool>("timestamps")?.unwrap_or(false);
    out.tail_lines = opts.opt::<i64>("tail_lines")?;
    out.since_seconds = opts.opt::<i64>("since_seconds")?;
    out.limit_bytes = opts.opt::<i64>("limit_bytes")?;
    Ok(out)
}

/// Get one resource by name. Requires `k8s`.
///
/// {resource} fields:
///   `apiVersion` (string) Required. `"v1"` or `"group/version"`.
///   `kind` (string) Required.
///   `namespace` (string) Namespace for a namespaced kind. Omitted uses the
///     client default namespace.
///   `plural` and `scope` (string) Both required together to identify the
///     resource directly and skip discovery, for restricted RBAC or a new CRD.
///     `scope` is `"namespaced"` or `"cluster"`.
///
/// {opts} fields:
///   `resource_version` (string) Exact resource version to read.
///   `subresource` (string) `"status"` reads the status subresource.
///
/// @param resource table Resource descriptor (see above).
/// @param name string Object name.
/// @param opts table? Options (see above).
/// @return (table?, string?) The object, or nil plus an error string.
/// @example
/// local deploy, err = client:get({ apiVersion = "apps/v1", kind = "Deployment" }, "web")
#[lua_fn]
async fn get(
    lua: Lua,
    this: UserDataRef<Client>,
    resource: Table,
    name: String,
    opts: Option<Table>,
) -> LuaResult<Pair<LuaValue>> {
    require(&lua, &this.perms, Permission::K8s)?;
    let desc = parse_resource(&resource, false, "nigiri.k8s.Client:get")?;
    let parsed_opts = parse_get_opts(opts.as_ref())?;
    let env = this.snapshot();
    drop(this);
    drop(resource);
    drop(opts);
    let resolved = try_pair!(resolve_resource(&env.client, &env.discovery, &desc).await);
    let api = build_api(
        &env.client,
        &resolved,
        desc.namespace.as_deref(),
        &env.namespace,
    );
    let result = if parsed_opts.status_subresource {
        api.get_status(&name).await
    } else {
        let params = match &parsed_opts.resource_version {
            Some(version) => GetParams::at(version),
            None => GetParams::default(),
        };
        api.get_with(&name, &params).await
    };
    let object = try_pair!(result.map_err(|error| format_kube_error(&error)));
    Ok((Some(to_lua(&lua, &object)?), None))
}

/// List resources. Requires `k8s`.
///
/// {resource} fields are the same as `get`, except that `namespace = "*"`
/// lists every namespace.
///
/// {opts} fields:
///   `labels` (string) Label selector.
///   `fields` (string) Field selector.
///   `limit` (integer) Page size.
///   `continue_token` (string) Continue a previous list.
///   `resource_version` (string) Resource version to list at.
///
/// @param resource table Resource descriptor.
/// @param opts table? Options (see above).
/// @return (table?, string?) The list object, or nil plus an error string.
/// @example
/// local pods, err = client:list({ apiVersion = "v1", kind = "Pod", namespace = "*" })
#[lua_fn]
async fn list(
    lua: Lua,
    this: UserDataRef<Client>,
    resource: Table,
    opts: Option<Table>,
) -> LuaResult<Pair<LuaValue>> {
    require(&lua, &this.perms, Permission::K8s)?;
    let desc = parse_resource(&resource, true, "nigiri.k8s.Client:list")?;
    let parsed_opts = parse_list_opts(opts.as_ref())?;
    let env = this.snapshot();
    drop(this);
    drop(resource);
    drop(opts);
    let resolved = try_pair!(resolve_resource(&env.client, &env.discovery, &desc).await);
    let api = build_api(
        &env.client,
        &resolved,
        desc.namespace.as_deref(),
        &env.namespace,
    );
    let mut params = ListParams::default();
    if let Some(labels) = &parsed_opts.labels {
        params = params.labels(labels);
    }
    if let Some(fields) = &parsed_opts.fields {
        params = params.fields(fields);
    }
    if let Some(limit) = parsed_opts.limit {
        params = params.limit(limit);
    }
    if let Some(token) = &parsed_opts.continue_token {
        params = params.continue_token(token);
    }
    params.resource_version = parsed_opts.resource_version;
    let list = try_pair!(
        api.list(&params)
            .await
            .map_err(|error| format_kube_error(&error))
    );
    Ok((Some(to_lua(&lua, &list)?), None))
}

/// Create a resource. Requires `k8s`.
///
/// {object} needs `apiVersion`, `kind` and `metadata.name`. For a namespaced
/// kind, a missing `metadata.namespace` is filled from the resolved namespace.
///
/// {opts} fields:
///   `dry_run` (boolean) Ask the server to validate without persisting
///     (default false).
///
/// @param object table Resource object.
/// @param opts table? Options (see above).
/// @return (table?, string?) The created object, or nil plus an error string.
/// @example
/// local pod = { apiVersion = "v1", kind = "Pod", metadata = { name = "web" }, spec = {} }
/// local created, err = client:create(pod, { dry_run = true })
#[lua_fn]
async fn create(
    lua: Lua,
    this: UserDataRef<Client>,
    object: Table,
    opts: Option<Table>,
) -> LuaResult<Pair<LuaValue>> {
    require(&lua, &this.perms, Permission::K8s)?;
    let parsed = parse_object(&lua, &object, "nigiri.k8s.Client:create")?;
    let parsed_opts = parse_object_opts(
        opts.as_ref(),
        &CREATE_OPTIONS,
        false,
        "nigiri.k8s.Client:create",
    )?;
    let env = this.snapshot();
    drop(this);
    drop(object);
    drop(opts);
    let prepared =
        try_pair!(prepare_object(&env.client, &env.discovery, &env.namespace, parsed).await);
    let data: DynamicObject = serde_json::from_value(prepared.json)
        .map_err(|error| mlua::Error::runtime(format!("nigiri.k8s.Client:create: {error}")))?;
    let params = PostParams {
        dry_run: parsed_opts.dry_run,
        ..PostParams::default()
    };
    let created = try_pair!(
        prepared
            .api
            .create(&params, &data)
            .await
            .map_err(|error| format_kube_error(&error))
    );
    Ok((Some(to_lua(&lua, &created)?), None))
}

/// Replace a resource. Requires `k8s`.
///
/// {object} needs `apiVersion`, `kind`, `metadata.name` and the
/// `metadata.resourceVersion` the server expects. For a namespaced kind, a
/// missing `metadata.namespace` is filled from the resolved namespace.
///
/// {opts} fields:
///   `dry_run` (boolean) Ask the server to validate without persisting
///     (default false).
///   `subresource` (string) `"status"` replaces the status subresource.
///
/// @param object table Resource object.
/// @param opts table? Options (see above).
/// @return (table?, string?) The replaced object, or nil plus an error string.
/// @example
/// local updated, err = client:replace(obj, { subresource = "status" })
#[lua_fn]
async fn replace(
    lua: Lua,
    this: UserDataRef<Client>,
    object: Table,
    opts: Option<Table>,
) -> LuaResult<Pair<LuaValue>> {
    require(&lua, &this.perms, Permission::K8s)?;
    let parsed = parse_object(&lua, &object, "nigiri.k8s.Client:replace")?;
    let parsed_opts = parse_object_opts(
        opts.as_ref(),
        &REPLACE_OPTIONS,
        true,
        "nigiri.k8s.Client:replace",
    )?;
    let env = this.snapshot();
    drop(this);
    drop(object);
    drop(opts);
    let prepared =
        try_pair!(prepare_object(&env.client, &env.discovery, &env.namespace, parsed).await);
    let name = prepared.name.clone();
    let data: DynamicObject = serde_json::from_value(prepared.json)
        .map_err(|error| mlua::Error::runtime(format!("nigiri.k8s.Client:replace: {error}")))?;
    let params = PostParams {
        dry_run: parsed_opts.dry_run,
        ..PostParams::default()
    };
    let replaced = if parsed_opts.status_subresource {
        prepared.api.replace_status(&name, &params, &data).await
    } else {
        prepared.api.replace(&name, &params, &data).await
    };
    let replaced = try_pair!(replaced.map_err(|error| format_kube_error(&error)));
    Ok((Some(to_lua(&lua, &replaced)?), None))
}

async fn send_patch<P: Serialize + Debug>(
    api: &Api<DynamicObject>,
    name: &str,
    params: &PatchParams,
    patch: &Patch<P>,
    status_subresource: bool,
) -> Result<DynamicObject, KubeError> {
    if status_subresource {
        api.patch_status(name, params, patch).await
    } else {
        api.patch(name, params, patch).await
    }
}

/// Patch a resource. Requires `k8s`.
///
/// {patch} is converted from a Lua table to JSON. Use an object for merge and
/// strategic patches and an array of operations for a JSON patch.
///
/// {opts} fields:
///   `type` (string) `"merge"`, `"strategic"` or `"json"` (default `"merge"`).
///   `dry_run` (boolean) Ask the server to validate without persisting
///     (default false).
///   `field_manager` (string) Field manager, default the client's.
///   `subresource` (string) `"status"` patches the status subresource.
///
/// @param resource table Resource descriptor.
/// @param name string Object name.
/// @param patch table Patch body.
/// @param opts table? Options (see above).
/// @return (table?, string?) The patched object, or nil plus an error string.
/// @example
/// local scaled, err = client:patch(
///   { apiVersion = "apps/v1", kind = "Deployment" },
///   "web",
///   { spec = { replicas = 3 } }
/// )
#[lua_fn]
async fn patch(
    lua: Lua,
    this: UserDataRef<Client>,
    resource: Table,
    name: String,
    patch: Table,
    opts: Option<Table>,
) -> LuaResult<Pair<LuaValue>> {
    require(&lua, &this.perms, Permission::K8s)?;
    let desc = parse_resource(&resource, false, "nigiri.k8s.Client:patch")?;
    let parsed_opts = parse_patch_opts(opts.as_ref())?;
    let patch_json = lua_to_json(&lua, &LuaValue::Table(patch.clone()))?;
    if !matches!(parsed_opts.kind, PatchKind::Json) && !patch_json.is_object() {
        return Err(mlua::Error::runtime(format!(
            "nigiri.k8s.Client:patch: {PATCH_CONTENT_OBJECT_ERR}"
        )));
    }
    let env = this.snapshot();
    drop(this);
    drop(resource);
    drop(patch);
    drop(opts);
    let resolved = try_pair!(resolve_resource(&env.client, &env.discovery, &desc).await);
    let api = build_api(
        &env.client,
        &resolved,
        desc.namespace.as_deref(),
        &env.namespace,
    );
    let field_manager = parsed_opts
        .field_manager
        .unwrap_or_else(|| env.field_manager.clone());
    let params = PatchParams {
        dry_run: parsed_opts.dry_run,
        field_manager: Some(field_manager),
        ..PatchParams::default()
    };
    let result = match parsed_opts.kind {
        PatchKind::Merge => {
            send_patch(
                &api,
                &name,
                &params,
                &Patch::Merge(&patch_json),
                parsed_opts.status_subresource,
            )
            .await
        }
        PatchKind::Strategic => {
            send_patch(
                &api,
                &name,
                &params,
                &Patch::Strategic(&patch_json),
                parsed_opts.status_subresource,
            )
            .await
        }
        PatchKind::Json => {
            let patch = try_pair!(
                serde_json::from_value::<JsonPatch>(patch_json)
                    .map_err(|error| format!("invalid json patch: {error}"))
            );
            send_patch(
                &api,
                &name,
                &params,
                &Patch::<JsonValue>::Json(patch),
                parsed_opts.status_subresource,
            )
            .await
        }
    };
    let patched = try_pair!(result.map_err(|error| format_kube_error(&error)));
    Ok((Some(to_lua(&lua, &patched)?), None))
}

/// Apply a resource with server-side apply. Requires `k8s`.
///
/// {object} needs `apiVersion`, `kind` and `metadata.name`. For a namespaced
/// kind, a missing `metadata.namespace` is filled from the resolved namespace.
///
/// {opts} fields:
///   `force` (boolean) Force ownership on conflicts (default false).
///   `dry_run` (boolean) Ask the server to validate without persisting
///     (default false).
///   `field_manager` (string) Field manager, default the client's.
///
/// @param object table Resource object.
/// @param opts table? Options (see above).
/// @return (table?, string?) The applied object, or nil plus an error string.
/// @example
/// local applied, err = client:apply({
///   apiVersion = "v1",
///   kind = "ConfigMap",
///   metadata = { name = "cfg" },
///   data = { mode = "prod" },
/// }, { force = true })
#[lua_fn]
async fn apply(
    lua: Lua,
    this: UserDataRef<Client>,
    object: Table,
    opts: Option<Table>,
) -> LuaResult<Pair<LuaValue>> {
    require(&lua, &this.perms, Permission::K8s)?;
    let parsed = parse_object(&lua, &object, "nigiri.k8s.Client:apply")?;
    let parsed_opts = parse_apply_opts(opts.as_ref())?;
    let env = this.snapshot();
    drop(this);
    drop(object);
    drop(opts);
    let prepared =
        try_pair!(prepare_object(&env.client, &env.discovery, &env.namespace, parsed).await);
    let field_manager = parsed_opts
        .field_manager
        .unwrap_or_else(|| env.field_manager.clone());
    let mut params = PatchParams::apply(&field_manager);
    if parsed_opts.force {
        params = params.force();
    }
    if parsed_opts.dry_run {
        params = params.dry_run();
    }
    let applied = try_pair!(
        prepared
            .api
            .patch(&prepared.name, &params, &Patch::Apply(&prepared.json),)
            .await
            .map_err(|error| format_kube_error(&error))
    );
    Ok((Some(to_lua(&lua, &applied)?), None))
}

/// Delete a resource. Requires `k8s`.
///
/// {opts} fields:
///   `dry_run` (boolean) Ask the server to validate without deleting
///     (default false).
///   `grace_period_seconds` (integer) Grace period before deletion.
///   `propagation_policy` (string) `"Background"`, `"Foreground"` or
///     `"Orphan"`.
///   `ignore_not_found` (boolean) Turn a 404 into `(true, nil)` (default
///     false).
///
/// @param resource table Resource descriptor.
/// @param name string Object name.
/// @param opts table? Options (see above).
/// @return (table|boolean?, string?) The deleted object or Status table, `true` for an ignored 404, or nil plus an error string.
/// @example
/// local deleted, err = client:delete(
///   { apiVersion = "apps/v1", kind = "Deployment" },
///   "web",
///   { propagation_policy = "Foreground" }
/// )
#[lua_fn]
async fn delete(
    lua: Lua,
    this: UserDataRef<Client>,
    resource: Table,
    name: String,
    opts: Option<Table>,
) -> LuaResult<Pair<LuaValue>> {
    require(&lua, &this.perms, Permission::K8s)?;
    let desc = parse_resource(&resource, false, "nigiri.k8s.Client:delete")?;
    let parsed_opts = parse_delete_opts(opts.as_ref())?;
    let env = this.snapshot();
    drop(this);
    drop(resource);
    drop(opts);
    let resolved = try_pair!(resolve_resource(&env.client, &env.discovery, &desc).await);
    let api = build_api(
        &env.client,
        &resolved,
        desc.namespace.as_deref(),
        &env.namespace,
    );
    let params = DeleteParams {
        dry_run: parsed_opts.dry_run,
        grace_period_seconds: parsed_opts.grace_period_seconds,
        propagation_policy: parsed_opts.propagation_policy.clone(),
        ..DeleteParams::default()
    };
    match api.delete(&name, &params).await {
        Ok(result) => match result {
            mlua::Either::Left(object) => Ok((Some(to_lua(&lua, &object)?), None)),
            mlua::Either::Right(status) => Ok((Some(to_lua(&lua, &status)?), None)),
        },
        Err(error)
            if parsed_opts.ignore_not_found
                && matches!(&error, KubeError::Api(status) if status.is_not_found()) =>
        {
            Ok((Some(LuaValue::Boolean(true)), None))
        }
        Err(error) => Ok(err_pair(format_kube_error(&error))),
    }
}

/// Watch resources. Requires `k8s`.
///
/// The server may end a watch on timeout, log compaction or a dropped
/// connection. Re-watch with the last seen `metadata.resourceVersion` when
/// `next()` returns `nil, nil` or an error.
///
/// {resource} fields are the same as `get`, except that `namespace = "*"`
/// watches every namespace.
///
/// {opts} fields:
///   `labels` (string) Label selector.
///   `fields` (string) Field selector.
///   `resource_version` (string) Resource version to start at (default `"0"`).
///   `timeout_seconds` (integer) Server-side watch timeout.
///
/// @param resource table Resource descriptor.
/// @param opts table? Options (see above).
/// @return (nigiri.k8s.Watch?, string?) The watch handle, or nil plus an error string.
/// @example
/// local watch, err = client:watch({ apiVersion = "v1", kind = "Pod" }, { labels = "app=web" })
/// if not watch then return nil, err end
/// while true do
///   local event, err = watch:next()
///   if err then break end
///   if not event then break end
///   print(event.type, event.object.metadata.name)
/// end
/// watch:close()
#[lua_fn]
async fn watch(
    _lua: Lua,
    this: UserDataRef<Client>,
    resource: Table,
    opts: Option<Table>,
) -> LuaResult<Pair<Watch>> {
    require(&_lua, &this.perms, Permission::K8s)?;
    let desc = parse_resource(&resource, true, "nigiri.k8s.Client:watch")?;
    let parsed_opts = parse_watch_opts(opts.as_ref())?;
    let env = this.snapshot();
    let perms = this.perms.clone();
    drop(this);
    drop(resource);
    drop(opts);
    let resolved = try_pair!(resolve_resource(&env.client, &env.discovery, &desc).await);
    let api = build_api(
        &env.client,
        &resolved,
        desc.namespace.as_deref(),
        &env.namespace,
    );
    let mut params = WatchParams::default();
    if let Some(labels) = &parsed_opts.labels {
        params = params.labels(labels);
    }
    if let Some(fields) = &parsed_opts.fields {
        params = params.fields(fields);
    }
    if let Some(timeout) = parsed_opts.timeout_seconds {
        params = params.timeout(timeout);
    }
    let stream = try_pair!(
        api.watch(&params, &parsed_opts.resource_version)
            .await
            .map_err(|error| format_kube_error(&error))
    );
    let stream: WatchStream = stream.boxed();
    Ok((
        Some(Watch {
            inner: Arc::new(AsyncMutex::new(Some(stream))),
            perms,
        }),
        None,
    ))
}

/// Read the next event from the watch. Requires `k8s`.
///
/// The event table has `type` (`"added"`, `"modified"`, `"deleted"` or
/// `"bookmark"`) and `object`. A clean end of stream answers `nil, nil`, and a
/// Kubernetes `ERROR` event or stream error answers `nil` plus an error string.
///
/// @return (table?, string?) The event, or nil at the end of the stream, or nil plus an error string.
/// @example
/// local event, err = watch:next()
/// if err then return nil, err end
/// if not event then return nil end
/// print(event.type)
#[lua_fn(name = "next")]
async fn watch_next(lua: Lua, this: UserDataRef<Watch>) -> LuaResult<Pair<Table>> {
    require(&lua, &this.perms, Permission::K8s)?;
    let inner = Arc::clone(&this.inner);
    drop(this);
    let mut guard = inner.lock().await;
    let Some(stream) = guard.as_mut() else {
        return Ok(err_pair(WATCH_CLOSED_ERR));
    };
    match stream.next().await {
        None => Ok((None, None)),
        Some(Ok(WatchEvent::Added(object))) => {
            watch_event_table(&lua, "added", &object).map(|table| (Some(table), None))
        }
        Some(Ok(WatchEvent::Modified(object))) => {
            watch_event_table(&lua, "modified", &object).map(|table| (Some(table), None))
        }
        Some(Ok(WatchEvent::Deleted(object))) => {
            watch_event_table(&lua, "deleted", &object).map(|table| (Some(table), None))
        }
        Some(Ok(WatchEvent::Bookmark(bookmark))) => {
            watch_event_table(&lua, "bookmark", &bookmark).map(|table| (Some(table), None))
        }
        Some(Ok(WatchEvent::Error(status))) => Ok(err_pair(format_status(&status))),
        Some(Err(error)) => Ok(err_pair(format_kube_error(&error))),
    }
}

fn watch_event_table(lua: &Lua, kind: &str, object: &impl Serialize) -> LuaResult<Table> {
    let table = lua.create_table()?;
    table.set("type", kind)?;
    table.set("object", to_lua(lua, object)?)?;
    Ok(table)
}

/// Close the watch and drop its stream. Extra calls do nothing.
///
/// @return
#[lua_fn(name = "close")]
fn watch_close(_lua: &Lua, this: &Watch) -> LuaResult<()> {
    close_stream(&this.inner);
    Ok(())
}

fn close_stream<T: Send + 'static>(inner: &Arc<AsyncMutex<Option<T>>>) {
    if let Ok(mut guard) = inner.try_lock() {
        *guard = None;
    } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let inner = Arc::clone(inner);
        handle.spawn(async move {
            *inner.lock().await = None;
        });
    }
}

/// Stream logs from a pod. Requires `k8s`.
///
/// Pod logs only. A cancelled Lua task drops the in-flight read. The stream
/// ends cleanly with `nil, nil` at EOF.
///
/// {opts} fields:
///   `namespace` (string) Pod namespace, default the client's.
///   `container` (string) Container name.
///   `follow` (boolean) Follow the stream (default false).
///   `previous` (boolean) Return the previous container's logs.
///   `timestamps` (boolean) Prefix lines with timestamps.
///   `tail_lines` (integer) Number of lines from the end.
///   `since_seconds` (integer) Only logs newer than this many seconds.
///   `limit_bytes` (integer) Maximum bytes to return.
///
/// @param name string Pod name.
/// @param opts table? Options (see above).
/// @return (nigiri.k8s.LogStream?, string?) The log stream, or nil plus an error string.
/// @example
/// local stream, err = client:logs("web-0", { container = "app", follow = true })
/// if not stream then return nil, err end
/// while true do
///   local line, err = stream:next()
///   if err then break end
///   if not line then break end
///   print(line)
/// end
/// stream:close()
#[lua_fn]
async fn logs(
    _lua: Lua,
    this: UserDataRef<Client>,
    name: String,
    opts: Option<Table>,
) -> LuaResult<Pair<LogStream>> {
    require(&_lua, &this.perms, Permission::K8s)?;
    let parsed_opts = parse_log_opts(opts.as_ref())?;
    let env = this.snapshot();
    let perms = this.perms.clone();
    drop(this);
    drop(opts);
    let namespace = parsed_opts
        .namespace
        .unwrap_or_else(|| env.namespace.clone());
    let api: Api<Pod> = Api::namespaced(env.client.clone(), &namespace);
    let params = LogParams {
        container: parsed_opts.container,
        follow: parsed_opts.follow,
        previous: parsed_opts.previous,
        timestamps: parsed_opts.timestamps,
        tail_lines: parsed_opts.tail_lines,
        since_seconds: parsed_opts.since_seconds,
        limit_bytes: parsed_opts.limit_bytes,
        ..LogParams::default()
    };
    let stream = try_pair!(
        api.log_stream(&name, &params)
            .await
            .map_err(|error| format_kube_error(&error))
    );
    let stream: Box<dyn AsyncBufRead + Unpin + Send> = Box::new(stream);
    Ok((
        Some(LogStream {
            inner: Arc::new(AsyncMutex::new(Some(stream))),
            perms,
        }),
        None,
    ))
}

/// Read the next line from the log stream. Requires `k8s`.
///
/// The trailing newline is removed. End of stream answers `nil, nil`, and a
/// read error answers `nil` plus an error string.
///
/// @return (string?, string?) The line, or nil at EOF, or nil plus an error string.
/// @example
/// local line, err = stream:next()
/// if err then return nil, err end
/// if not line then return nil end
/// print(line)
#[lua_fn(name = "next")]
async fn log_next(lua: Lua, this: UserDataRef<LogStream>) -> LuaResult<Pair<String>> {
    require(&lua, &this.perms, Permission::K8s)?;
    let inner = Arc::clone(&this.inner);
    drop(this);
    let mut guard = inner.lock().await;
    let Some(stream) = guard.as_mut() else {
        return Ok(err_pair(LOG_STREAM_CLOSED_ERR));
    };
    let mut line = String::new();
    match stream.read_line(&mut line).await {
        Ok(0) => Ok((None, None)),
        Ok(_) => {
            if line.ends_with('\n') {
                line.pop();
                if line.ends_with('\r') {
                    line.pop();
                }
            }
            Ok((Some(line), None))
        }
        Err(error) => Ok(err_pair(format!("log read failed: {error}"))),
    }
}

/// Close the log stream. Extra calls do nothing.
///
/// @return
#[lua_fn(name = "close")]
fn log_close(_lua: &Lua, this: &LogStream) -> LuaResult<()> {
    close_stream(&this.inner);
    Ok(())
}

lua_class! {
    /// A Kubernetes API client from `nigiri.k8s.client`.
    ///
    /// Every method requires the `k8s` permission. Resource descriptors name
    /// `apiVersion` and `kind`; namespaced kinds default to the client's
    /// namespace. Cancelling a Lua task drops the in-flight request and aborts
    /// the call, so a cancelled write may already have reached the API server.
    "nigiri.k8s.Client" => Client, CLIENT_DOCS [
        get, list, create, replace, patch, apply, delete, watch, logs,
    ]
}

lua_class! {
    /// A watch stream from `nigiri.k8s.Client:watch`.
    ///
    /// The server can end a watch on timeout, log compaction or a dropped
    /// connection. Re-watch with the last seen `metadata.resourceVersion` when
    /// `next()` answers `nil, nil` or an error. Dropping the handle also drops
    /// the stream.
    "nigiri.k8s.Watch" => Watch, WATCH_DOCS [watch_next, watch_close]
}

lua_class! {
    /// A pod log stream from `nigiri.k8s.Client:logs`.
    ///
    /// Dropping the handle on garbage collection drops the reader.
    "nigiri.k8s.LogStream" => LogStream, LOG_STREAM_DOCS [log_next, log_close]
}

lua_table! {
    /// Kubernetes primitives for plugins, backed by the `kube` client.
    ///
    /// Every call requires the `k8s` permission. The API server comes from the
    /// kubeconfig and is not subject to `net_hosts` or the `nigiri.net` SSRF
    /// guard. Standard kubeconfig resolution and exec credential plugins run
    /// under this permission, because the user controls the kubeconfig.
    ///
    /// ```lua
    /// local client, err = nigiri.k8s.client()
    /// if not client then return nil, err end
    /// local pods, err = client:list({ apiVersion = "v1", kind = "Pod" })
    /// ```
    "nigiri.k8s" => pub(crate) fn create_k8s_table(permissions: &PluginPermissions, reach: PluginReach), DOCS [
        client(permissions, reach),
    ]
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use mlua::Value;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinHandle;

    use super::*;
    use crate::plugin_permissions::{Ceiling, OUTSIDE_CEILING};

    const TEST_TOKEN: &str = "test-token";
    const SERVICE_ACCOUNT_DISCOVERY_ACCEPT: &str = "apidiscovery.k8s.io";
    const PERMISSION_DENIED_PREFIX: &str = "permission denied: 'k8s'";
    const CONTEXT_MAIN_NS: &str = "ctxns";
    const CONTEXT_ALT_NS: &str = "altns";

    #[derive(Clone, Debug)]
    struct TestRequest {
        method: String,
        path: String,
        query: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl TestRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        }

        fn query_params(&self) -> Vec<(String, String)> {
            self.query
                .split('&')
                .filter(|pair| !pair.is_empty())
                .map(|pair| {
                    let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                    (percent_decode(key), percent_decode(value))
                })
                .collect()
        }

        fn param(&self, name: &str) -> Option<String> {
            self.query_params()
                .into_iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value)
        }

        fn json(&self) -> Option<JsonValue> {
            serde_json::from_slice(&self.body).ok()
        }

        fn content_type(&self) -> Option<&str> {
            self.header("content-type")
        }

        fn accepts_aggregated_discovery(&self) -> bool {
            self.header("accept")
                .is_some_and(|accept| accept.contains(SERVICE_ACCOUNT_DISCOVERY_ACCEPT))
        }
    }

    fn percent_decode(input: &str) -> String {
        let bytes = input.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'+' => {
                    out.push(b' ');
                    index += 1;
                }
                b'%' if index + 2 < bytes.len() => {
                    let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
                    if let Ok(byte) = u8::from_str_radix(hex, 16) {
                        out.push(byte);
                        index += 3;
                    } else {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
                byte => {
                    out.push(byte);
                    index += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    #[derive(Clone)]
    struct TestResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: TestBody,
    }

    #[derive(Clone)]
    enum TestBody {
        Full(Vec<u8>),
        Chunked(Vec<Vec<u8>>),
        Aborted(Vec<u8>),
    }

    impl TestResponse {
        fn json(value: JsonValue) -> Self {
            Self::json_status(200, value)
        }

        fn json_status(status: u16, value: JsonValue) -> Self {
            Self {
                status,
                headers: vec![("content-type".into(), "application/json".into())],
                body: TestBody::Full(serde_json::to_vec(&value).unwrap()),
            }
        }

        fn error(status: u16, reason: &str, message: &str) -> Self {
            Self::json_status(
                status,
                json!({
                    "kind": "Status",
                    "apiVersion": "v1",
                    "status": "Failure",
                    "reason": reason,
                    "message": message,
                    "code": status,
                }),
            )
        }

        fn chunked(chunks: impl IntoIterator<Item = impl Into<Vec<u8>>>) -> Self {
            Self {
                status: 200,
                headers: vec![("content-type".into(), "application/json".into())],
                body: TestBody::Chunked(chunks.into_iter().map(Into::into).collect()),
            }
        }

        fn aborted(bytes: impl Into<Vec<u8>>) -> Self {
            Self {
                status: 200,
                headers: vec![("content-type".into(), "text/plain".into())],
                body: TestBody::Aborted(bytes.into()),
            }
        }
    }

    type Responder = Arc<dyn Fn(&TestRequest) -> TestResponse + Send + Sync>;

    struct FakeServer {
        addr: SocketAddr,
        requests: Arc<Mutex<Vec<TestRequest>>>,
        task: JoinHandle<()>,
    }

    impl Drop for FakeServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl FakeServer {
        async fn start<F>(responder: F) -> Self
        where
            F: Fn(&TestRequest) -> TestResponse + Send + Sync + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let responder: Responder = Arc::new(responder);
            let recorded = Arc::clone(&requests);
            let task = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let responder = Arc::clone(&responder);
                    let recorded = Arc::clone(&recorded);
                    tokio::spawn(async move {
                        serve_connection(stream, responder, recorded).await;
                    });
                }
            });
            Self {
                addr,
                requests,
                task,
            }
        }

        fn url(&self) -> String {
            format!("http://{}", self.addr)
        }

        fn requests(&self) -> Vec<TestRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    fn reason_phrase(status: u16) -> &'static str {
        match status {
            200 => "OK",
            201 => "Created",
            404 => "Not Found",
            500 => "Internal Server Error",
            _ => "Status",
        }
    }

    async fn serve_connection(
        stream: TcpStream,
        responder: Responder,
        requests: Arc<Mutex<Vec<TestRequest>>>,
    ) {
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let request_line = line.trim_end_matches(['\r', '\n']);
            if request_line.is_empty() {
                continue;
            }
            let mut parts = request_line.split(' ');
            let method = parts.next().unwrap_or_default().to_owned();
            let target = parts.next().unwrap_or_default().to_owned();
            let mut headers = Vec::new();
            loop {
                let mut header_line = String::new();
                match reader.read_line(&mut header_line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let header_line = header_line.trim_end_matches(['\r', '\n']);
                if header_line.is_empty() {
                    break;
                }
                if let Some((key, value)) = header_line.split_once(':') {
                    headers.push((key.trim().to_ascii_lowercase(), value.trim().to_owned()));
                }
            }
            let content_length = headers
                .iter()
                .find(|(key, _)| key == "content-length")
                .and_then(|(_, value)| value.parse::<usize>().ok())
                .unwrap_or(0);
            let mut body = vec![0; content_length];
            if content_length > 0 && reader.read_exact(&mut body).await.is_err() {
                break;
            }
            let (path, query) = target
                .split_once('?')
                .map(|(path, query)| (path.to_owned(), query.to_owned()))
                .unwrap_or_else(|| (target.clone(), String::new()));
            let request = TestRequest {
                method,
                path,
                query,
                headers,
                body,
            };
            requests.lock().unwrap().push(request.clone());
            let response = responder(&request);
            let mut head = format!(
                "HTTP/1.1 {} {}\r\n",
                response.status,
                reason_phrase(response.status)
            );
            for (key, value) in &response.headers {
                head.push_str(&format!("{key}: {value}\r\n"));
            }
            let close = matches!(response.body, TestBody::Aborted(_));
            match response.body {
                TestBody::Full(bytes) => {
                    head.push_str(&format!("content-length: {}\r\n\r\n", bytes.len()));
                    if write_half.write_all(head.as_bytes()).await.is_err()
                        || write_half.write_all(&bytes).await.is_err()
                    {
                        break;
                    }
                }
                TestBody::Chunked(chunks) => {
                    head.push_str("transfer-encoding: chunked\r\n\r\n");
                    if write_half.write_all(head.as_bytes()).await.is_err() {
                        break;
                    }
                    let mut ok = true;
                    for chunk in chunks {
                        let prefix = format!("{:x}\r\n", chunk.len());
                        if write_half.write_all(prefix.as_bytes()).await.is_err()
                            || write_half.write_all(&chunk).await.is_err()
                            || write_half.write_all(b"\r\n").await.is_err()
                        {
                            ok = false;
                            break;
                        }
                    }
                    if !ok || write_half.write_all(b"0\r\n\r\n").await.is_err() {
                        break;
                    }
                }
                TestBody::Aborted(bytes) => {
                    head.push_str("transfer-encoding: chunked\r\n\r\n");
                    if write_half.write_all(head.as_bytes()).await.is_err() {
                        break;
                    }
                    let prefix = format!("{:x}\r\n", bytes.len());
                    if write_half.write_all(prefix.as_bytes()).await.is_err()
                        || write_half.write_all(&bytes).await.is_err()
                        || write_half.write_all(b"\r\n").await.is_err()
                    {
                        break;
                    }
                }
            }
            if write_half.flush().await.is_err() {
                break;
            }
            if close {
                break;
            }
        }
    }

    fn v2_resource(resource: &str, kind: &str, scope: &str) -> JsonValue {
        json!({
            "resource": resource,
            "responseKind": { "kind": kind },
            "scope": scope,
            "verbs": ["get", "list", "watch", "create", "update", "patch", "delete"],
        })
    }

    fn v2_discovery(path: &str, crd_present: bool) -> Option<JsonValue> {
        match path {
            "/apis" => {
                let mut items = vec![json!({
                    "metadata": { "name": "apps" },
                    "versions": [{
                        "version": "v1",
                        "freshness": "Current",
                        "resources": [v2_resource("deployments", "Deployment", "Namespaced")],
                    }],
                })];
                if crd_present {
                    items.push(json!({
                        "metadata": { "name": "example.com" },
                        "versions": [{
                            "version": "v1",
                            "freshness": "Current",
                            "resources": [v2_resource("widgets", "Widget", "Namespaced")],
                        }],
                    }));
                }
                Some(json!({
                    "kind": "APIGroupDiscoveryList",
                    "apiVersion": "apidiscovery.k8s.io/v2",
                    "items": items,
                }))
            }
            "/api" => Some(json!({
                "kind": "APIGroupDiscoveryList",
                "apiVersion": "apidiscovery.k8s.io/v2",
                "items": [{
                    "versions": [{
                        "version": "v1",
                        "freshness": "Current",
                        "resources": [
                            v2_resource("pods", "Pod", "Namespaced"),
                            v2_resource("configmaps", "ConfigMap", "Namespaced"),
                            v2_resource("nodes", "Node", "Cluster"),
                        ],
                    }],
                }],
            })),
            _ => None,
        }
    }

    fn legacy_resource(name: &str, kind: &str, namespaced: bool) -> JsonValue {
        json!({
            "name": name,
            "singularName": name.trim_end_matches('s'),
            "namespaced": namespaced,
            "kind": kind,
            "verbs": ["get", "list", "watch", "create", "update", "patch", "delete"],
        })
    }

    fn legacy_discovery(path: &str, crd_present: bool) -> Option<JsonValue> {
        match path {
            "/apis" => {
                let mut groups = vec![json!({
                    "name": "apps",
                    "versions": [{ "groupVersion": "apps/v1", "version": "v1" }],
                    "preferredVersion": { "groupVersion": "apps/v1", "version": "v1" },
                })];
                if crd_present {
                    groups.push(json!({
                        "name": "example.com",
                        "versions": [{ "groupVersion": "example.com/v1", "version": "v1" }],
                        "preferredVersion": { "groupVersion": "example.com/v1", "version": "v1" },
                    }));
                }
                Some(json!({
                    "kind": "APIGroupList",
                    "apiVersion": "v1",
                    "groups": groups,
                }))
            }
            "/api" => Some(json!({
                "kind": "APIVersions",
                "apiVersion": "v1",
                "versions": ["v1"],
            })),
            "/api/v1" => Some(json!({
                "kind": "APIResourceList",
                "apiVersion": "v1",
                "groupVersion": "v1",
                "resources": [
                    legacy_resource("pods", "Pod", true),
                    legacy_resource("configmaps", "ConfigMap", true),
                    legacy_resource("nodes", "Node", false),
                ],
            })),
            "/apis/apps/v1" => Some(json!({
                "kind": "APIResourceList",
                "apiVersion": "v1",
                "groupVersion": "apps/v1",
                "resources": [legacy_resource("deployments", "Deployment", true)],
            })),
            "/apis/example.com/v1" if crd_present => Some(json!({
                "kind": "APIResourceList",
                "apiVersion": "v1",
                "groupVersion": "example.com/v1",
                "resources": [legacy_resource("widgets", "Widget", true)],
            })),
            _ => None,
        }
    }

    fn sample_object(
        api_version: &str,
        kind: &str,
        namespace: Option<&str>,
        name: &str,
    ) -> JsonValue {
        let mut metadata = json!({ "name": name, "resourceVersion": "7" });
        if let Some(namespace) = namespace {
            metadata["namespace"] = json!(namespace);
        }
        json!({
            "apiVersion": api_version,
            "kind": kind,
            "metadata": metadata,
            "spec": { "value": "x", "nullable": null },
        })
    }

    fn sample_list() -> JsonValue {
        json!({
            "apiVersion": "apps/v1",
            "kind": "DeploymentList",
            "metadata": { "resourceVersion": "42", "continue": "tok" },
            "items": [
                sample_object("apps/v1", "Deployment", Some(CONTEXT_MAIN_NS), "web"),
                sample_object("apps/v1", "Deployment", Some(CONTEXT_MAIN_NS), "api"),
            ],
        })
    }

    fn is_list_path(path: &str) -> bool {
        path.ends_with("/deployments") || path == "/api/v1/nodes" || path.ends_with("/pods")
    }

    fn base_response(request: &TestRequest, crd_present: bool) -> TestResponse {
        if request.accepts_aggregated_discovery()
            && let Some(body) = v2_discovery(&request.path, crd_present)
        {
            return TestResponse::json(body);
        }
        if let Some(body) = legacy_discovery(&request.path, crd_present) {
            return TestResponse::json(body);
        }
        match request.method.as_str() {
            "GET" if is_list_path(&request.path) => TestResponse::json(sample_list()),
            "GET" => TestResponse::json(sample_object(
                "apps/v1",
                "Deployment",
                Some(CONTEXT_MAIN_NS),
                "web",
            )),
            "POST" | "PUT" => {
                let body = request.json().unwrap_or_else(|| json!({}));
                if body.is_object() {
                    TestResponse::json(body)
                } else {
                    TestResponse::json(sample_object("apps/v1", "Deployment", Some("web"), "web"))
                }
            }
            "PATCH" => TestResponse::json(sample_object(
                "apps/v1",
                "Deployment",
                Some(CONTEXT_MAIN_NS),
                "web",
            )),
            "DELETE" => {
                if request.path.ends_with("/missing") {
                    TestResponse::error(404, "NotFound", "deployments.apps \"missing\" not found")
                } else {
                    TestResponse::json(sample_object(
                        "apps/v1",
                        "Deployment",
                        Some(CONTEXT_MAIN_NS),
                        "web",
                    ))
                }
            }
            _ => TestResponse::error(405, "MethodNotAllowed", "unexpected request"),
        }
    }

    fn write_kubeconfig(dir: &tempfile::TempDir, server_url: &str) -> String {
        let path = dir.path().join("config");
        let yaml = format!(
            "apiVersion: v1\nkind: Config\ncurrent-context: main\nclusters:\n- name: local\n  cluster:\n    server: {server_url}\nusers:\n- name: local-user\n  user:\n    token: {TEST_TOKEN}\ncontexts:\n- name: main\n  context:\n    cluster: local\n    user: local-user\n    namespace: {CONTEXT_MAIN_NS}\n- name: alt\n  context:\n    cluster: local\n    user: local-user\n    namespace: {CONTEXT_ALT_NS}\n"
        );
        std::fs::write(&path, yaml).unwrap();
        path.to_str().unwrap().to_owned()
    }

    fn lua_with_k8s(perms: PluginPermissions) -> Lua {
        let lua = Lua::new();
        let table = create_k8s_table(&lua, &perms, PluginReach::new(perms.clone())).unwrap();
        lua.globals().set("k8s", table).unwrap();
        lua.globals().set("NIL", Value::NULL).unwrap();
        lua
    }

    #[tokio::test]
    async fn client_loads_kubeconfig_context_namespace_and_field_manager() {
        let server = FakeServer::start(|request| base_response(request, false)).await;
        let dir = tempfile::tempdir().unwrap();
        let kubeconfig = write_kubeconfig(&dir, &server.url());
        let lua = lua_with_k8s(PluginPermissions::trusted());
        let source = format!(
            r#"
local kc = {kubeconfig:?}
local client = assert(k8s.client({{ kubeconfig = kc }}))
local desc = {{ apiVersion = "apps/v1", kind = "Deployment", namespace = "web" }}
local got, err = client:get(desc, "web")
assert(got, err)
local alt = assert(k8s.client({{ kubeconfig = kc, context = "alt" }}))
got, err = alt:get({{ apiVersion = "apps/v1", kind = "Deployment" }}, "web")
assert(got, err)
local overridden = assert(k8s.client({{ kubeconfig = kc, context = "alt", namespace = "override", field_manager = "custom" }}))
got, err = overridden:get({{ apiVersion = "apps/v1", kind = "Deployment" }}, "web")
assert(got, err)
got, err = overridden:apply({{ apiVersion = "apps/v1", kind = "Deployment", metadata = {{ name = "web" }} }})
assert(got, err)
local default_fm = assert(k8s.client({{ kubeconfig = kc }}))
got, err = default_fm:apply({{ apiVersion = "apps/v1", kind = "Deployment", metadata = {{ name = "web" }} }})
assert(got, err)
"#,
            kubeconfig = kubeconfig
        );
        lua.load(source).exec_async().await.unwrap();

        let get_paths: Vec<_> = server
            .requests()
            .into_iter()
            .filter(|request| request.method == "GET" && request.path.ends_with("/deployments/web"))
            .map(|request| request.path)
            .collect();
        assert_eq!(
            get_paths,
            vec![
                "/apis/apps/v1/namespaces/web/deployments/web".to_owned(),
                "/apis/apps/v1/namespaces/altns/deployments/web".to_owned(),
                "/apis/apps/v1/namespaces/override/deployments/web".to_owned(),
            ]
        );
        let applies: Vec<_> = server
            .requests()
            .into_iter()
            .filter(|request| request.method == "PATCH")
            .map(|request| request.param("fieldManager").unwrap_or_default())
            .collect();
        assert_eq!(applies, vec!["custom".to_owned(), "nigiri".to_owned()]);

        lua.load(
            r#"
local missing_client, err = k8s.client({ kubeconfig = "/definitely/missing/config" })
assert(missing_client == nil and err and err ~= "")
"#,
        )
        .exec_async()
        .await
        .unwrap();

        lua.load(format!(
            r#"
local bad_context, err = k8s.client({{ kubeconfig = {kubeconfig:?}, context = "nope" }})
assert(bad_context == nil and err and err ~= "")
"#
        ))
        .exec_async()
        .await
        .unwrap();

        let error = lua
            .load(format!(
                r#"k8s.client({{ kubeconfig = {kubeconfig:?}, bogus = true }})"#,
                kubeconfig = kubeconfig
            ))
            .exec_async()
            .await
            .unwrap_err();
        assert!(error.to_string().contains("unknown field"), "got {error}");
    }

    #[tokio::test]
    async fn get_and_list_paths_queries_and_decoding() {
        let server = FakeServer::start(|request| base_response(request, false)).await;
        let dir = tempfile::tempdir().unwrap();
        let kubeconfig = write_kubeconfig(&dir, &server.url());
        let lua = lua_with_k8s(PluginPermissions::trusted());
        let source = format!(
            r#"
local client = assert(k8s.client({{ kubeconfig = {kubeconfig:?} }}))
local deploy = {{ apiVersion = "apps/v1", kind = "Deployment" }}
local got, err = client:get(deploy, "web")
assert(got, err)
assert(got.metadata.name == "web")
assert(got.spec.nullable == NIL and got.spec.nullable ~= nil)
got, err = client:get(deploy, "web", {{ resource_version = "7" }})
assert(got, err)
got, err = client:get(deploy, "web", {{ subresource = "status" }})
assert(got, err)
got, err = client:get({{ apiVersion = "v1", kind = "Node" }}, "node1")
assert(got, err)
local list, err = client:list(deploy, {{ labels = "app=web", fields = "metadata.name=web", limit = 10, continue_token = "tok" }})
assert(list, err)
assert(list.metadata.resourceVersion == "42")
assert(list.metadata["continue"] == "tok")
assert(list.items[1].metadata.name == "web" and list.items[2].metadata.name == "api")
assert(list.items[1].spec.nullable == NIL and list.items[1].spec.nullable ~= nil)
list, err = client:list(deploy, {{ resource_version = "42" }})
assert(list, err)
list, err = client:list({{ apiVersion = "apps/v1", kind = "Deployment", namespace = "*" }})
assert(list, err)
list, err = client:list({{ apiVersion = "v1", kind = "Node" }})
assert(list, err)
"#,
            kubeconfig = kubeconfig
        );
        lua.load(source).exec_async().await.unwrap();

        let gets: Vec<_> = server
            .requests()
            .into_iter()
            .filter(|request| request.method == "GET")
            .collect();
        assert!(gets.iter().any(|request| request.path
            == "/apis/apps/v1/namespaces/ctxns/deployments/web"
            && request.param("resourceVersion").is_none()));
        assert!(gets.iter().any(|request| request.path
            == "/apis/apps/v1/namespaces/ctxns/deployments/web"
            && request.param("resourceVersion").as_deref() == Some("7")));
        assert!(
            gets.iter()
                .any(|request| request.path.ends_with("/deployments/web/status"))
        );
        assert!(
            gets.iter()
                .any(|request| request.path == "/api/v1/nodes/node1")
        );

        let lists: Vec<_> = server
            .requests()
            .into_iter()
            .filter(|request| request.method == "GET" && is_list_path(&request.path))
            .collect();
        let selected = lists
            .iter()
            .find(|request| request.param("labelSelector").is_some())
            .expect("selector list request");
        assert_eq!(selected.path, "/apis/apps/v1/namespaces/ctxns/deployments");
        assert_eq!(selected.param("labelSelector").as_deref(), Some("app=web"));
        assert_eq!(
            selected.param("fieldSelector").as_deref(),
            Some("metadata.name=web")
        );
        assert_eq!(selected.param("limit").as_deref(), Some("10"));
        assert_eq!(selected.param("continue").as_deref(), Some("tok"));
        assert_eq!(selected.param("resourceVersion"), None);
        let versioned = lists
            .iter()
            .find(|request| request.param("resourceVersion").as_deref() == Some("42"))
            .expect("resourceVersion list");
        assert_eq!(versioned.path, "/apis/apps/v1/namespaces/ctxns/deployments");
        assert!(
            lists
                .iter()
                .any(|request| request.path == "/apis/apps/v1/deployments")
        );
        assert!(lists.iter().any(|request| request.path == "/api/v1/nodes"));
    }

    #[tokio::test]
    async fn create_and_replace_fill_namespace_and_target_subresources() {
        let server = FakeServer::start(|request| base_response(request, false)).await;
        let dir = tempfile::tempdir().unwrap();
        let kubeconfig = write_kubeconfig(&dir, &server.url());
        let lua = lua_with_k8s(PluginPermissions::trusted());
        let source = format!(
            r#"
client = assert(k8s.client({{ kubeconfig = {kubeconfig:?} }}))
local created, err = client:create({{
  apiVersion = "apps/v1",
  kind = "Deployment",
  metadata = {{ name = "web" }},
  spec = {{ replicas = 2 }},
}})
assert(created, err)
assert(created.metadata.namespace == "ctxns" and created.spec.replicas == 2)
created, err = client:create({{
  apiVersion = "apps/v1",
  kind = "Deployment",
  metadata = {{ name = "web", namespace = "other" }},
}}, {{ dry_run = true }})
assert(created, err)
local node, err = client:create({{
  apiVersion = "v1",
  kind = "Node",
  metadata = {{ name = "node1" }},
}})
assert(node, err)
node, err = client:create({{ apiVersion = "v1", kind = "Node", metadata = {{ name = "node1" }} }}, {{ dry_run = true }})
assert(node, err)
local replaced, err = client:replace({{
  apiVersion = "apps/v1",
  kind = "Deployment",
  metadata = {{ name = "web", resourceVersion = "5" }},
  spec = {{ replicas = 3 }},
}})
assert(replaced, err)
replaced, err = client:replace({{
  apiVersion = "apps/v1",
  kind = "Deployment",
  metadata = {{ name = "web" }},
  status = {{ availableReplicas = 1 }},
}}, {{ subresource = "status", dry_run = true }})
assert(replaced, err)
"#,
            kubeconfig = kubeconfig
        );
        lua.load(source).exec_async().await.unwrap();

        let creates: Vec<_> = server
            .requests()
            .into_iter()
            .filter(|request| request.method == "POST" && request.path.ends_with("/deployments"))
            .collect();
        assert_eq!(creates.len(), 2);
        assert_eq!(
            creates[0].path,
            "/apis/apps/v1/namespaces/ctxns/deployments"
        );
        let body = creates[0].json().unwrap();
        assert_eq!(body["metadata"]["name"], "web");
        assert_eq!(body["metadata"]["namespace"], "ctxns");
        assert_eq!(body["spec"]["replicas"], 2);
        assert_eq!(
            creates[1].path,
            "/apis/apps/v1/namespaces/other/deployments"
        );
        assert_eq!(creates[1].param("dryRun").as_deref(), Some("All"));
        assert_eq!(creates[1].json().unwrap()["metadata"]["namespace"], "other");

        let node_creates: Vec<_> = server
            .requests()
            .into_iter()
            .filter(|request| request.method == "POST" && request.path == "/api/v1/nodes")
            .collect();
        assert_eq!(node_creates.len(), 2);
        assert!(
            node_creates[0].json().unwrap()["metadata"]
                .get("namespace")
                .is_none()
        );
        assert_eq!(node_creates[1].param("dryRun").as_deref(), Some("All"));

        let replaces: Vec<_> = server
            .requests()
            .into_iter()
            .filter(|request| request.method == "PUT")
            .collect();
        assert_eq!(replaces.len(), 2);
        assert_eq!(
            replaces[0].path,
            "/apis/apps/v1/namespaces/ctxns/deployments/web"
        );
        assert_eq!(
            replaces[0].json().unwrap()["metadata"]["namespace"],
            "ctxns"
        );
        assert_eq!(
            replaces[0].json().unwrap()["metadata"]["resourceVersion"],
            "5"
        );
        assert_eq!(
            replaces[1].path,
            "/apis/apps/v1/namespaces/ctxns/deployments/web/status"
        );
        assert_eq!(replaces[1].param("dryRun").as_deref(), Some("All"));

        let missing_name =
            lua.load(r#"client:create({ apiVersion = "v1", kind = "ConfigMap", metadata = {} })"#);
        let error = missing_name.exec_async().await.unwrap_err();
        assert!(error.to_string().contains("metadata.name"), "got {error}");
    }

    #[tokio::test]
    async fn patch_and_apply_content_types_queries_and_bodies() {
        let server = FakeServer::start(|request| base_response(request, false)).await;
        let dir = tempfile::tempdir().unwrap();
        let kubeconfig = write_kubeconfig(&dir, &server.url());
        let lua = lua_with_k8s(PluginPermissions::trusted());
        let source = format!(
            r#"
client = assert(k8s.client({{ kubeconfig = {kubeconfig:?}, namespace = "web" }}))
local cm = {{ apiVersion = "v1", kind = "ConfigMap", plural = "configmaps", scope = "namespaced" }}
local patched, err = client:patch(cm, "cfg", {{ data = {{ a = "b" }} }})
assert(patched, err)
patched, err = client:patch(cm, "cfg", {{ data = {{ a = "c" }} }}, {{ type = "strategic", dry_run = true, field_manager = "fm" }})
assert(patched, err)
patched, err = client:patch(cm, "cfg", {{ {{ op = "replace", path = "/data/a", value = "d" }} }}, {{ type = "json" }})
assert(patched, err)
patched, err = client:patch(cm, "cfg", {{ status = {{ ready = true }} }}, {{ subresource = "status" }})
assert(patched, err)
local applied, err = client:apply({{
  apiVersion = "v1",
  kind = "ConfigMap",
  metadata = {{ name = "cfg" }},
  data = {{ mode = "prod" }},
}}, {{ force = true, dry_run = true, field_manager = "apply-fm" }})
assert(applied, err)
applied, err = client:apply({{
  apiVersion = "v1",
  kind = "ConfigMap",
  metadata = {{ name = "cfg" }},
}})
assert(applied, err)
"#,
            kubeconfig = kubeconfig
        );
        lua.load(source).exec_async().await.unwrap();

        let patches: Vec<_> = server
            .requests()
            .into_iter()
            .filter(|request| request.method == "PATCH")
            .collect();
        assert_eq!(patches.len(), 6);
        assert_eq!(patches[0].path, "/api/v1/namespaces/web/configmaps/cfg");
        assert_eq!(
            patches[0].content_type(),
            Some("application/merge-patch+json")
        );
        assert_eq!(patches[0].json().unwrap(), json!({"data": {"a": "b"}}));
        assert_eq!(patches[0].param("fieldManager").as_deref(), Some("nigiri"));
        assert_eq!(
            patches[1].content_type(),
            Some("application/strategic-merge-patch+json")
        );
        assert_eq!(patches[1].param("dryRun").as_deref(), Some("All"));
        assert_eq!(patches[1].param("fieldManager").as_deref(), Some("fm"));
        assert_eq!(
            patches[2].content_type(),
            Some("application/json-patch+json")
        );
        assert_eq!(
            patches[2].json().unwrap(),
            json!([{"op": "replace", "path": "/data/a", "value": "d"}])
        );
        assert_eq!(patches[2].path, "/api/v1/namespaces/web/configmaps/cfg");
        assert_eq!(
            patches[3].path,
            "/api/v1/namespaces/web/configmaps/cfg/status"
        );
        assert_eq!(
            patches[4].content_type(),
            Some("application/apply-patch+yaml")
        );
        assert_eq!(patches[4].param("force").as_deref(), Some("true"));
        assert_eq!(patches[4].param("dryRun").as_deref(), Some("All"));
        assert_eq!(
            patches[4].param("fieldManager").as_deref(),
            Some("apply-fm")
        );
        assert_eq!(patches[4].json().unwrap()["metadata"]["namespace"], "web");
        assert_eq!(
            patches[5].content_type(),
            Some("application/apply-patch+yaml")
        );
        assert_eq!(patches[5].param("force"), None);
        assert_eq!(patches[5].param("dryRun"), None);
        assert_eq!(patches[5].param("fieldManager").as_deref(), Some("nigiri"));

        let bad_type = lua.load(
            r#"client:patch({ apiVersion = "v1", kind = "ConfigMap", plural = "configmaps", scope = "namespaced" }, "cfg", {}, { type = "bogus" })"#,
        );
        let error = bad_type.exec_async().await.unwrap_err();
        assert!(error.to_string().contains("invalid type"), "got {error}");

        let missing_name = lua.load(
            r#"client:apply({ apiVersion = "v1", kind = "ConfigMap", plural = "configmaps", scope = "namespaced", metadata = {} })"#,
        );
        let error = missing_name.exec_async().await.unwrap_err();
        assert!(error.to_string().contains("metadata.name"), "got {error}");
    }

    #[tokio::test]
    async fn delete_handles_status_404_and_params() {
        let server = FakeServer::start(|request| {
            if request.path.ends_with("/deployments/status-deleted") {
                return TestResponse::json(json!({
                    "kind": "Status",
                    "apiVersion": "v1",
                    "status": "Success",
                    "code": 200,
                }));
            }
            base_response(request, false)
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let kubeconfig = write_kubeconfig(&dir, &server.url());
        let lua = lua_with_k8s(PluginPermissions::trusted());
        let source = format!(
            r#"
client = assert(k8s.client({{ kubeconfig = {kubeconfig:?} }}))
local deploy = {{ apiVersion = "apps/v1", kind = "Deployment" }}
local deleted, err = client:delete(deploy, "web", {{ dry_run = true, grace_period_seconds = 5, propagation_policy = "Foreground" }})
assert(deleted, err)
assert(deleted.metadata.name == "web")
local status, err = client:delete(deploy, "status-deleted")
assert(status, err)
assert(status.code == 200 and status.kind == nil)
local missing, err = client:delete(deploy, "missing")
assert(missing == nil and err, tostring(err))
assert(err:find("NotFound"), tostring(err))
local ignored, err = client:delete(deploy, "missing", {{ ignore_not_found = true }})
assert(ignored == true and err == nil, tostring(err))
"#,
            kubeconfig = kubeconfig
        );
        lua.load(source).exec_async().await.unwrap();

        let deletes: Vec<_> = server
            .requests()
            .into_iter()
            .filter(|request| request.method == "DELETE")
            .collect();
        assert_eq!(deletes.len(), 4);
        assert_eq!(
            deletes[0].path,
            "/apis/apps/v1/namespaces/ctxns/deployments/web"
        );
        let body = deletes[0].json().unwrap();
        assert_eq!(body["dryRun"], json!(["All"]));
        assert_eq!(body["gracePeriodSeconds"], 5);
        assert_eq!(body["propagationPolicy"], "Foreground");

        let bad_policy = lua.load(
            r#"client:delete({ apiVersion = "apps/v1", kind = "Deployment" }, "web", { propagation_policy = "Nope" })"#,
        );
        let error = bad_policy.exec_async().await.unwrap_err();
        assert!(
            error.to_string().contains("propagation_policy"),
            "got {error}"
        );
    }

    #[tokio::test]
    async fn discovery_is_lazy_cached_refreshed_on_miss_and_bypassable() {
        let crd_present = Arc::new(AtomicBool::new(false));
        let server = {
            let crd_present = Arc::clone(&crd_present);
            FakeServer::start(move |request| {
                base_response(request, crd_present.load(Ordering::SeqCst))
            })
            .await
        };
        let dir = tempfile::tempdir().unwrap();
        let kubeconfig = write_kubeconfig(&dir, &server.url());
        let lua = lua_with_k8s(PluginPermissions::trusted());
        let source = format!(
            r#"
client = assert(k8s.client({{ kubeconfig = {kubeconfig:?} }}))
local deploy = {{ apiVersion = "apps/v1", kind = "Deployment" }}
assert(client:get(deploy, "one"))
assert(client:list(deploy))
local widget = {{ apiVersion = "example.com/v1", kind = "Widget" }}
local missing, err = client:get(widget, "w1")
assert(missing == nil and err, tostring(err))
assert(err:find("unknown resource"), tostring(err))
"#,
            kubeconfig = kubeconfig
        );
        lua.load(source).exec_async().await.unwrap();

        let aggregated_discovery_calls = |server: &FakeServer| {
            server
                .requests()
                .into_iter()
                .filter(|request| request.accepts_aggregated_discovery() && request.path == "/apis")
                .count()
        };
        assert_eq!(aggregated_discovery_calls(&server), 2);

        crd_present.store(true, Ordering::SeqCst);
        lua.load(
            r#"
assert(client:get({ apiVersion = "example.com/v1", kind = "Widget" }, "w1"))
"#,
        )
        .exec_async()
        .await
        .unwrap();
        assert_eq!(aggregated_discovery_calls(&server), 3);

        let explicit_server = FakeServer::start(|request| {
            if request.accepts_aggregated_discovery()
                || request.path == "/apis"
                || request.path == "/api"
            {
                return TestResponse::error(500, "InternalError", "discovery should not run");
            }
            base_response(request, false)
        })
        .await;
        let explicit_dir = tempfile::tempdir().unwrap();
        let explicit_kubeconfig = write_kubeconfig(&explicit_dir, &explicit_server.url());
        let explicit_lua = lua_with_k8s(PluginPermissions::trusted());
        explicit_lua
            .load(format!(
                r#"
local client = assert(k8s.client({{ kubeconfig = {kubeconfig:?} }}))
local desc = {{ apiVersion = "apps/v1", kind = "Deployment", plural = "deployments", scope = "namespaced" }}
assert(client:get(desc, "web"))
assert(client:list(desc))
"#,
                kubeconfig = explicit_kubeconfig
            ))
            .exec_async()
            .await
            .unwrap();
        let explicit_requests = explicit_server.requests();
        assert_eq!(explicit_requests.len(), 2);
        assert!(
            explicit_requests
                .iter()
                .all(|request| !request.path.starts_with("/api")
                    || request.path.starts_with("/apis/apps/v1"))
        );
        assert!(
            explicit_requests
                .iter()
                .any(|request| request.path == "/apis/apps/v1/namespaces/ctxns/deployments/web")
        );

        let wildcard_error = lua
            .load(
                r#"client:get({ apiVersion = "apps/v1", kind = "Deployment", plural = "deployments", scope = "namespaced", namespace = "*" }, "web")"#,
            )
            .exec_async()
            .await
            .unwrap_err();
        assert!(
            wildcard_error.to_string().contains("\"*\""),
            "got {wildcard_error}"
        );
    }

    #[tokio::test]
    async fn discovery_falls_back_to_legacy_endpoints() {
        let server = FakeServer::start(|request| {
            if request.accepts_aggregated_discovery() {
                return TestResponse::error(404, "NotFound", "aggregated discovery unsupported");
            }
            base_response(request, false)
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let kubeconfig = write_kubeconfig(&dir, &server.url());
        let lua = lua_with_k8s(PluginPermissions::trusted());
        lua.load(format!(
            r#"
local client = assert(k8s.client({{ kubeconfig = {kubeconfig:?} }}))
local got, err = client:get({{ apiVersion = "apps/v1", kind = "Deployment" }}, "web")
assert(got, err)
"#
        ))
        .exec_async()
        .await
        .unwrap();
        let paths: Vec<_> = server
            .requests()
            .into_iter()
            .map(|request| request.path)
            .collect();
        assert!(paths.iter().any(|path| path == "/apis/apps/v1"));
        assert!(paths.iter().any(|path| path == "/api/v1"));
    }

    #[tokio::test]
    async fn watch_events_queries_clean_end_and_close() {
        let server = FakeServer::start(|request| {
            if request.method == "GET"
                && request.path.ends_with("/deployments")
                && request.param("watch").as_deref() == Some("true")
            {
                let added = format!(
                    "{}\n",
                    json!({
                        "type": "ADDED",
                        "object": sample_object("apps/v1", "Deployment", Some("web"), "web"),
                    })
                );
                let split = added.len() / 2;
                let modified = format!(
                    "{}\n",
                    json!({
                        "type": "MODIFIED",
                        "object": sample_object("apps/v1", "Deployment", Some("web"), "web"),
                    })
                );
                let deleted = format!(
                    "{}\n",
                    json!({
                        "type": "DELETED",
                        "object": sample_object("apps/v1", "Deployment", Some("web"), "web"),
                    })
                );
                let bookmark = format!(
                    "{}\n",
                    json!({
                        "type": "BOOKMARK",
                        "object": {
                            "apiVersion": "apps/v1",
                            "kind": "Deployment",
                            "metadata": { "resourceVersion": "9" },
                        },
                    })
                );
                return TestResponse::chunked(vec![
                    added.as_bytes()[..split].to_vec(),
                    format!("{}{}", &added[split..], modified).into_bytes(),
                    deleted.into_bytes(),
                    bookmark.into_bytes(),
                ]);
            }
            base_response(request, false)
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let kubeconfig = write_kubeconfig(&dir, &server.url());
        let lua = lua_with_k8s(PluginPermissions::trusted());
        lua.load(format!(
            r#"
client = assert(k8s.client({{ kubeconfig = {kubeconfig:?} }}))
local desc = {{ apiVersion = "apps/v1", kind = "Deployment", namespace = "web" }}
local watch = assert(client:watch(desc, {{
  labels = "app=web",
  fields = "metadata.name=web",
  resource_version = "7",
  timeout_seconds = 30,
}}))
local types = {{ "added", "modified", "deleted", "bookmark" }}
for i = 1, 4 do
  local event, err = watch:next()
  assert(event, err)
  assert(event.type == types[i], tostring(event.type))
  if i == 4 then
    assert(event.object.metadata.resourceVersion == "9")
  else
    assert(event.object.metadata.name == "web")
    assert(event.object.spec.nullable == NIL and event.object.spec.nullable ~= nil)
  end
end
local event, err = watch:next()
assert(event == nil and err == nil, tostring(err))
watch:close()
local closed, err = watch:next()
assert(closed == nil and err and err:find("closed"), tostring(err))
watch:close()
local default_watch = assert(client:watch(desc))
default_watch:close()
"#,
            kubeconfig = kubeconfig
        ))
        .exec_async()
        .await
        .unwrap();

        let watch_requests: Vec<_> = server
            .requests()
            .into_iter()
            .filter(|request| {
                request.method == "GET"
                    && request.path == "/apis/apps/v1/namespaces/web/deployments"
                    && request.param("watch").as_deref() == Some("true")
            })
            .collect();
        assert_eq!(watch_requests.len(), 2);
        let request = &watch_requests[0];
        assert_eq!(request.param("labelSelector").as_deref(), Some("app=web"));
        assert_eq!(
            request.param("fieldSelector").as_deref(),
            Some("metadata.name=web")
        );
        assert_eq!(request.param("resourceVersion").as_deref(), Some("7"));
        assert_eq!(request.param("timeoutSeconds").as_deref(), Some("30"));
        assert_eq!(
            request.param("allowWatchBookmarks").as_deref(),
            Some("true")
        );
        assert_eq!(
            watch_requests[1].param("resourceVersion").as_deref(),
            Some("0")
        );
    }

    #[tokio::test]
    async fn watch_error_event_stream_error_and_http_error() {
        let server = FakeServer::start(|request| {
            if request.method == "GET" && request.param("watch").as_deref() == Some("true") {
                return match request.param("resourceVersion").as_deref() {
                    Some("error-event") => TestResponse::chunked(vec![
                        format!(
                            "{}\n",
                            json!({
                                "type": "ERROR",
                                "object": {
                                    "kind": "Status",
                                    "apiVersion": "v1",
                                    "status": "Failure",
                                    "reason": "Expired",
                                    "message": "too old resource version",
                                    "code": 410,
                                },
                            })
                        )
                        .into_bytes(),
                    ]),
                    Some("bad-json") => TestResponse::chunked(vec![b"not-json\n".to_vec()]),
                    Some("http-error") => {
                        TestResponse::error(500, "InternalError", "watch unavailable")
                    }
                    _ => base_response(request, false),
                };
            }
            base_response(request, false)
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let kubeconfig = write_kubeconfig(&dir, &server.url());
        let lua = lua_with_k8s(PluginPermissions::trusted());
        lua.load(format!(
            r#"
client = assert(k8s.client({{ kubeconfig = {kubeconfig:?} }}))
local desc = {{ apiVersion = "apps/v1", kind = "Deployment" }}
local watch = assert(client:watch(desc, {{ resource_version = "error-event" }}))
local event, err = watch:next()
assert(event == nil and err and err:find("Expired"), tostring(err))
watch:close()
watch = assert(client:watch(desc, {{ resource_version = "bad-json" }}))
event, err = watch:next()
assert(event == nil and err and err ~= "", tostring(err))
watch:close()
local failed, err = client:watch(desc, {{ resource_version = "http-error" }})
assert(failed == nil and err and err:find("InternalError"), tostring(err))
"#,
            kubeconfig = kubeconfig
        ))
        .exec_async()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn logs_lines_across_chunks_options_and_eof() {
        let server = FakeServer::start(|request| {
            if request.method == "GET" && request.path.ends_with("/log") {
                return TestResponse::chunked(vec![
                    b"hello".to_vec(),
                    b" world\nsec".to_vec(),
                    b"ond\nlast".to_vec(),
                ]);
            }
            base_response(request, false)
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let kubeconfig = write_kubeconfig(&dir, &server.url());
        let lua = lua_with_k8s(PluginPermissions::trusted());
        lua.load(format!(
            r#"
client = assert(k8s.client({{ kubeconfig = {kubeconfig:?} }}))
local stream, err = client:logs("web-0", {{
  namespace = "podsns",
  container = "app",
  follow = true,
  previous = true,
  timestamps = true,
  tail_lines = 5,
  since_seconds = 10,
  limit_bytes = 1024,
}})
assert(stream, err)
local expected = {{ "hello world", "second", "last" }}
for i = 1, 3 do
  local line, err = stream:next()
  assert(line == expected[i], tostring(line))
end
local line, err = stream:next()
assert(line == nil and err == nil, tostring(err))
stream:close()
line, err = stream:next()
assert(line == nil and err and err:find("closed"), tostring(err))
stream:close()
local default_stream = assert(client:logs("other"))
default_stream:close()
"#,
            kubeconfig = kubeconfig
        ))
        .exec_async()
        .await
        .unwrap();

        let log_requests: Vec<_> = server
            .requests()
            .into_iter()
            .filter(|request| request.method == "GET" && request.path.ends_with("/log"))
            .collect();
        assert_eq!(log_requests.len(), 2);
        let request = &log_requests[0];
        assert_eq!(request.path, "/api/v1/namespaces/podsns/pods/web-0/log");
        assert_eq!(request.param("container").as_deref(), Some("app"));
        assert_eq!(request.param("follow").as_deref(), Some("true"));
        assert_eq!(request.param("previous").as_deref(), Some("true"));
        assert_eq!(request.param("timestamps").as_deref(), Some("true"));
        assert_eq!(request.param("tailLines").as_deref(), Some("5"));
        assert_eq!(request.param("sinceSeconds").as_deref(), Some("10"));
        assert_eq!(request.param("limitBytes").as_deref(), Some("1024"));
        let request = &log_requests[1];
        assert_eq!(request.path, "/api/v1/namespaces/ctxns/pods/other/log");
        assert_eq!(request.param("container"), None);
        assert_eq!(request.param("follow"), None);
    }

    #[tokio::test]
    async fn logs_http_error_and_aborted_stream() {
        let server = FakeServer::start(|request| {
            if request.method == "GET" && request.path.ends_with("/pods/http-error/log") {
                return TestResponse::error(500, "InternalError", "logs unavailable");
            }
            if request.method == "GET" && request.path.ends_with("/pods/aborted/log") {
                return TestResponse::aborted(b"line\n".to_vec());
            }
            base_response(request, false)
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let kubeconfig = write_kubeconfig(&dir, &server.url());
        let lua = lua_with_k8s(PluginPermissions::trusted());
        lua.load(format!(
            r#"
client = assert(k8s.client({{ kubeconfig = {kubeconfig:?} }}))
local stream, err = client:logs("http-error")
assert(stream == nil and err and err:find("InternalError"), tostring(err))
stream = assert(client:logs("aborted"))
local line, err = stream:next()
assert(line == "line", tostring(err))
line, err = stream:next()
assert(line == nil and err and err ~= "", tostring(err))
stream:close()
"#,
            kubeconfig = kubeconfig
        ))
        .exec_async()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn permission_checks_guard_require_ceiling_and_handles() {
        let denied = lua_with_k8s(PluginPermissions::denied());
        let error = denied.load("k8s.client()").exec_async().await.unwrap_err();
        assert!(
            error.to_string().contains(PERMISSION_DENIED_PREFIX),
            "got {error}"
        );

        let lua = Lua::new();
        lua.globals().set("NIL", Value::NULL).unwrap();
        let config = Config::new("http://127.0.0.1:1".parse().unwrap());
        let denied_client = Client {
            client: KubeClient::try_from(config).unwrap(),
            namespace: "default".into(),
            field_manager: DEFAULT_FIELD_MANAGER.into(),
            perms: PluginPermissions::denied(),
            discovery: Arc::new(AsyncMutex::new(None)),
        };
        lua.globals()
            .set("client", lua.create_userdata(denied_client).unwrap())
            .unwrap();
        let error = lua
            .load(
                r#"client:list({ apiVersion = "v1", kind = "Pod", plural = "pods", scope = "namespaced" })"#,
            )
            .exec_async()
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains(PERMISSION_DENIED_PREFIX),
            "got {error}"
        );

        let denied_watch = Watch {
            inner: Arc::new(AsyncMutex::new(None)),
            perms: PluginPermissions::denied(),
        };
        lua.globals()
            .set("watch", lua.create_userdata(denied_watch).unwrap())
            .unwrap();
        let error = lua.load("watch:next()").exec_async().await.unwrap_err();
        assert!(
            error.to_string().contains(PERMISSION_DENIED_PREFIX),
            "got {error}"
        );
        lua.load("watch:close()").exec_async().await.unwrap();

        let denied_stream = LogStream {
            inner: Arc::new(AsyncMutex::new(None)),
            perms: PluginPermissions::denied(),
        };
        lua.globals()
            .set("stream", lua.create_userdata(denied_stream).unwrap())
            .unwrap();
        let error = lua.load("stream:next()").exec_async().await.unwrap_err();
        assert!(
            error.to_string().contains(PERMISSION_DENIED_PREFIX),
            "got {error}"
        );
        lua.load("stream:close()").exec_async().await.unwrap();

        let server = FakeServer::start(|request| base_response(request, false)).await;
        let dir = tempfile::tempdir().unwrap();
        let kubeconfig = write_kubeconfig(&dir, &server.url());
        let owner: Arc<str> = Arc::from("plugin-k8s");
        let perms = PluginPermissions::trusted().owned_by(Arc::clone(&owner));
        let lua = lua_with_k8s(perms);
        lua.load(format!(
            r#"client = assert(k8s.client({{ kubeconfig = {kubeconfig:?} }}))"#
        ))
        .exec_async()
        .await
        .unwrap();
        lua.set_app_data(Ceiling(
            PluginPermissions::from_approved(["fs_read"]).owned_by(owner),
        ));
        let error = lua
            .load(
                r#"client:list({ apiVersion = "v1", kind = "Pod", plural = "pods", scope = "namespaced" })"#,
            )
            .exec_async()
            .await
            .unwrap_err();
        assert!(error.to_string().contains(OUTSIDE_CEILING), "got {error}");
    }
}
