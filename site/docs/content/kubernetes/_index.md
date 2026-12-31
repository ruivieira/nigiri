+++
title = "Kubernetes"
weight = 29
[extra]
group = "Guides"
+++

# Kubernetes

Lua plugins can read and change Kubernetes resources through `nigiri.k8s`.
The module exposes generic primitives built on the `kube` client, so a plugin
can build its own tools for deployments, custom resources or cluster
inspection without a typed binding per resource.

## Setup

Add the `k8s` permission to the plugin manifest:

```toml
# plugin.toml
[permissions]
k8s = true
```

Create a client with `nigiri.k8s.client(opts?)`. The call returns a
`(client, err)` pair.

```lua
local client, err = nigiri.k8s.client()
if not client then return nil, err end
```

Options are optional:

| Option | Meaning |
|--------|---------|
| `kubeconfig` | Path to a kubeconfig file |
| `context` | Context name to select |
| `namespace` | Default namespace for calls that omit one |
| `field_manager` | Default field manager for apply and patch, `"nigiri"` by default |

Without `kubeconfig`, the client reads `KUBECONFIG` and `~/.kube/config`, then
falls back to the in-cluster service account. The client uses the context
namespace by default, or `"default"` when the context has none.

The API server comes from the kubeconfig, which the user controls. Calls do
not use `net_hosts` or the `nigiri.net` SSRF guard. Exec credential plugins in
the kubeconfig run under the `k8s` permission, so a plugin granted `k8s` can
run the credential helpers the user configured.

## Resource descriptors

Resource methods take a descriptor table:

```lua
local deploy = { apiVersion = "apps/v1", kind = "Deployment" }
```

| Field | Meaning |
|-------|---------|
| `apiVersion` | Required. `"v1"` or `"group/version"` |
| `kind` | Required |
| `namespace` | Namespace for a namespaced kind. Omitted uses the client default. `"*"` means every namespace and is valid only for `list` and `watch` |
| `plural` and `scope` | Both required together to skip discovery |

Discovery runs lazily on the first call that needs it and is cached per
client. It uses aggregated discovery when the server supports it and falls
back to the older discovery endpoints otherwise. A miss refreshes discovery
once, so a custom resource installed after the client was created resolves on
the next call.

Pass `plural` and `scope` to bypass discovery, for example under restricted
RBAC where discovery is denied, or for a new custom resource:

```lua
local widget = {
  apiVersion = "example.com/v1",
  kind = "Widget",
  plural = "widgets",
  scope = "namespaced",
}
```

`scope` is `"namespaced"` or `"cluster"`.

## Reading and listing

```lua
local deployment, err = client:get(deploy, "web")
local pods, err = client:list({ apiVersion = "v1", kind = "Pod", namespace = "web" })
```

`get` takes an optional second table with `resource_version` and
`subresource = "status"`. `list` accepts `labels`, `fields`, `limit`,
`continue_token` and `resource_version`. A list returns the full list object,
including `items`, `metadata.resourceVersion` and `metadata.continue`.

JSON null values become `nigiri.NIL`, so an object decoded by `list` can be
changed and handed back to `create` or `replace` without losing null fields.

## Writing

| Call | Use |
|------|-----|
| `client:create(object, opts?)` | Create a resource |
| `client:replace(object, opts?)` | Replace a resource at its `metadata.resourceVersion` |
| `client:patch(resource, name, patch, opts?)` | Merge, strategic or JSON patch |
| `client:apply(object, opts?)` | Server-side apply |
| `client:delete(resource, name, opts?)` | Delete a resource |

`create`, `replace` and `apply` take a full object with `apiVersion`, `kind`
and `metadata.name`. A missing `metadata.namespace` is filled from the
resolved namespace for a namespaced kind.

`patch` takes a Lua table converted to JSON. The `type` option selects
`"merge"` (the default), `"strategic"` or `"json"`. JSON patches take an array
of operations. `subresource = "status"` targets the status subresource for
`get`, `replace` and `patch`. `dry_run = true` sends the request with
`dryRun=All`.

```lua
local patched, err = client:patch(
  { apiVersion = "apps/v1", kind = "Deployment", namespace = "web" },
  "web",
  { spec = { replicas = 3 } }
)

local applied, err = client:apply({
  apiVersion = "v1",
  kind = "ConfigMap",
  metadata = { name = "config" },
  data = { mode = "prod" },
}, { field_manager = "my-plugin" })
```

`delete` accepts `dry_run`, `grace_period_seconds`, `propagation_policy`
(`"Background"`, `"Foreground"` or `"Orphan"`) and `ignore_not_found`. A 404
is an error by default, and `ignore_not_found = true` turns it into
`(true, nil)`.

## Watch

`watch(resource, opts?)` returns a handle once the server accepts the watch.
Options are `labels`, `fields`, `resource_version` (default `"0"`) and
`timeout_seconds`.

`watch:next()` returns `(event, err)`. An event has `type` (`"added"`,
`"modified"`, `"deleted"` or `"bookmark"`) and `object`. A clean end of stream
answers `(nil, nil)`. A Kubernetes `ERROR` event or a stream error answers
`(nil, err)`.

The server can end a watch at any time, for example on timeout, compaction or
a dropped connection. Remember the last seen resource version and start a new
watch from it:

```lua
local rv = "0"
while true do
  local watch, err = client:watch(desc, { resource_version = rv })
  if watch then
    while true do
      local event, err = watch:next()
      if err then break end
      if not event then break end
      local metadata = event.object and event.object.metadata
      if metadata and metadata.resourceVersion then
        rv = metadata.resourceVersion
      end
      handle(event)
    end
    watch:close()
  end
  nigiri.async.sleep(1)
end
```

`watch:close()` drops the stream immediately. Dropping the handle on garbage
collection also drops the stream.

## Pod logs

`logs(name, opts?)` streams logs from a pod. Options are `namespace`,
`container`, `follow`, `previous`, `timestamps`, `tail_lines`, `since_seconds`
and `limit_bytes`.

`stream:next()` returns `(line, err)` with the trailing newline removed. The
end of the stream is `(nil, nil)`, and a read error answers `(nil, err)`.

```lua
local stream, err = client:logs("web-0", { container = "app", follow = true })
if not stream then return nil, err end
while true do
  local line, err = stream:next()
  if err then
    nigiri.log.error(err)
    break
  end
  if not line then break end
  print(line)
end
stream:close()
```

## Errors and cancellation

Runtime failures return `(nil, err)`. Kubernetes API errors include the
status reason, HTTP code and message.

Each method requires `k8s`, and a handle created with the client checks the
permission again on every call. Cancelling a Lua task drops the in-flight
request and aborts the call. A cancelled write may already have reached the API
server, so read the state back before retrying. Dropping a watch or log handle
on garbage collection drops its stream.

For the full signatures and options, see the [Lua API reference](/docs/lua-api/#nigiri-k8s). For how permissions work, see [permissions](/docs/permissions/).
