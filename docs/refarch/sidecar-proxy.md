# Reference Architecture: OAuth Sidecar Proxy

> **Note:** For xAI/Grok models, OpenCode ≥1.15.0 supports native xAI OAuth.
> The sidecar proxy is no longer required for OpenCode deployments.
> See [docs/xai-proxy.md](../xai-proxy.md) for the recommended approach.

This document describes the **sidecar proxy pattern** implemented by
`openab-auth-proxy` — a generic OAuth proxy that injects Bearer tokens into
upstream API requests.

## When to use this pattern

- Agents **without** built-in OAuth (Hermes, custom agents)
- Centralizing token management across multiple containers in a pod
- Proxying to any OAuth-protected API (not just xAI)

## Architecture

```
┌─ Kubernetes Pod ──────────────────────────────────────────────┐
│                                                               │
│  agent container (any OpenAI-compatible client)               │
│               │  POST /v1/chat/completions                    │
│               │  (no auth header needed)                      │
│               ▼                                               │
│         openab-auth-proxy :9090                               │
│           • Reads OAuth token from disk                       │
│           • Injects Authorization: Bearer header              │
│           • Auto-refreshes 120s before expiry                 │
│               │                                               │
│  Token: ~/.openab-auth-proxy/<provider>/tokens.json           │
└───────────────┼───────────────────────────────────────────────┘
                ▼
        upstream API (configured via TOML or xAI default)
```

## Configuration

Without a config file, `openab-auth-proxy` defaults to xAI/SuperGrok.

For other providers, create `auth-proxy.toml`:

```toml
[provider]
name = "my-provider"
discovery_url = "https://auth.example.com/.well-known/openid-configuration"
client_id = "my-client-id"
scopes = "openid offline_access api:access"
upstream_base_url = "https://api.example.com"
redirect_port = 8080
```

## Helm deployment (xAI example)

```bash
# 1. Login locally
openab-auth-proxy login-device

# 2. Create K8s secret
kubectl create secret generic auth-proxy-tokens \
  --from-file=tokens.json=$HOME/.openab-auth-proxy/xai/tokens.json

# 3. Deploy with sidecar (replace <digest> with your published image digest;
#    no in-repo workflow currently publishes openab-auth-proxy to GHCR)
helm install openab openab/openab \
  --set agents.mybot.command=opencode \
  --set-json 'agents.mybot.args=["acp"]' \
  --set-json 'agents.mybot.extraContainers=[{"name":"auth-proxy","image":"ghcr.io/openabdev/openab-auth-proxy@sha256:<digest>","args":["serve","--bind","0.0.0.0"],"ports":[{"containerPort":9090}],"volumeMounts":[{"name":"data","mountPath":"/home/agent"}]}]' \
  --set-json 'agents.mybot.extraInitContainers=[{"name":"copy-tokens","image":"busybox","command":["sh","-c","mkdir -p /dest/.openab-auth-proxy/xai && cp /src/tokens.json /dest/.openab-auth-proxy/xai/tokens.json"],"volumeMounts":[{"name":"tokens-src","mountPath":"/src","readOnly":true},{"name":"data","mountPath":"/dest"}]}]' \
  --set-json 'agents.mybot.extraVolumes=[{"name":"tokens-src","secret":{"secretName":"auth-proxy-tokens"}}]'
```

### Pinning and rollback (immutable digests)

Because mutable tags such as `:latest` can change silently and no GHCR publish workflow exists in this repository yet, always deploy and roll back `openab-auth-proxy` by immutable SHA-256 digest (or the full `<registry>/<repo>@sha256:<digest>` reference if using a self-hosted registry):

```bash
# Record the currently deployed image reference before upgrading
# Deployments use <fullname>-<agentKey> (e.g., openab-mybot for the example above)
kubectl get deployment <fullname>-<agentKey> \
  -o jsonpath='{range .spec.template.spec.containers[*]}{.name}: {.image}{"\n"}{end}' \
  | grep auth-proxy

# Roll back by pinning the previous known-good image reference/digest
helm upgrade openab openab/openab --reuse-values \
  --set-json 'agents.mybot.extraContainers=[{"name":"auth-proxy","image":"ghcr.io/openabdev/openab-auth-proxy@sha256:<previous-digest>","args":["serve","--bind","0.0.0.0"],"ports":[{"containerPort":9090}],"volumeMounts":[{"name":"data","mountPath":"/home/agent"}]}]'
```

> **Warning:** `--set-json 'agents.<agentKey>.extraContainers=[...]'` replaces the entire `extraContainers` array. If the agent has other sidecar containers, include all of them in the array or manage `extraContainers` in a Helm values file instead.

If you build locally from a specific commit, push with `docker buildx build` and capture the resulting digest (`--metadata-file` or `docker inspect --format '{{index .RepoDigests 0}}'`) so you can record it alongside your deployment config.

## Environment variables

| Variable | Default | Description |
|----------|---------|-------------|
| `AUTH_PROXY_TOKEN_PATH` | `~/.openab-auth-proxy/<provider>/tokens.json` | Token file location |
| `XAI_PROXY_TOKEN_PATH` | (legacy alias) | Backward-compatible |
| `RUST_LOG` | `openab_auth_proxy=info` | Log verbosity |

## See also

- [openab-auth-proxy source](../../openab-auth-proxy/) — Rust implementation
- [docs/xai-proxy.md](../xai-proxy.md) — xAI-specific quick-start
