# Deployment

This is the operator-facing deployment reference for `auto_review`. Start with
[Quickstart](./QUICKSTART.md) for the shortest path; return here for production
layouts and platform-specific details.

## Recommended production posture

Use the signed `auto-review` Linux binary archive for production. On supported
Linux hosts, the packaged binary attempts embedded OCI isolation by default. If
that is unavailable, startup fails closed unless you explicitly opt out with
`auto-review gateway --bare` or `AR_GATEWAY_BARE=true`. Bare mode is not
container-equivalent isolation.

The project does not publish an official Docker/OCI image as a first-class
artifact. Operators who want Docker, Podman, Kubernetes, or Helm deployments may
build and publish their own image from the binary package.

## Environment file

A minimal gateway env file looks like this:

```sh
FORGEJO_BASE_URL=https://forgejo.example.com
AR_FORGEJO_TOKEN=<bot PAT>
WEBHOOK_SECRET=<openssl rand -hex 32>
AR_CI_REVIEW_TOKEN=<openssl rand -hex 32>
LLM_BASE_URL=http://ollama.example.internal:11434
LLM_REASONING_MODEL=qwen2.5-coder:32b
# Set to true for OpenAI reasoning models (gpt-5.x, gpt-6.x, o-series).
# LLM_OMIT_TEMPERATURE=true

# Optional explicit persistence paths. If unset, the gateway chooses SQLite
# paths under its state directory; use :memory: only for volatile evaluation.
AR_LEARNINGS_DB=/var/lib/auto_review/learnings.db
AR_HISTORY_DB=/var/lib/auto_review/review_history.db
# Defaults to findings.db beside history. Set :memory: to avoid disk retention.
# AR_FINDINGS_DB=/var/lib/auto_review/findings.db
AR_VECTOR_DB=/var/lib/auto_review/vector.db
AR_DEDUP_DB=/var/lib/auto_review/webhook_dedup.db

# Optional LLM cost attribution overrides
# AR_PRICE_TABLE_PATH=/etc/auto_review/prices.json
# AR_REVIEW_COST_FOOTER=false

RUST_LOG=info,ar_gateway=debug
```

Keep this file out of Git and out of the Nix store. Use your platform's secret
manager for production.

## Custom container images

No official `auto_review` gateway image is published. If your production boundary
is Docker, Podman, Kubernetes, or a platform that consumes OCI images, build and
publish an operator-owned image that runs `auto-review gateway`, includes `git`
2.42 or newer (see [Git version](#git-version)), listens on `0.0.0.0:8080`, and stores persistent state under
`/var/lib/auto_review`. Set `AR_GATEWAY_EXTERNAL_ISOLATION=container` in the
image or deployment environment so the gateway reports the container boundary
instead of trying to enter the packaged embedded OCI launcher.

Example with an operator-owned Podman or Docker image:

```sh
podman run -d --name auto-review \
  --restart unless-stopped \
  --env-file /etc/auto_review/auto_review.env \
  -e AR_GATEWAY_EXTERNAL_ISOLATION=container \
  -p 127.0.0.1:8080:8080 \
  -v auto-review-state:/var/lib/auto_review \
  registry.example.com/auto-review/ar-gateway:latest
```

Put a TLS-terminating reverse proxy in front of `127.0.0.1:8080` and point
Forgejo webhooks at `https://reviewer.example.com/webhooks/forgejo`.

Treat operator-owned images as part of your deployment boundary: scan, sign, and
promote them with your normal platform controls.

## AWS Bedrock AgentCore runtime

The AgentCore path is for CI-invoked semantic review without a dedicated gateway
host. Build an operator-owned image that runs `auto-review agentcore serve` on
port 9000, configure `/ping` as the health path, and invoke `/invocations` only
after deterministic repository checks pass.

Deployment examples live under `deploy/agentcore/`:

- `Containerfile` shows the minimal runtime image shape.
- `runtime-config.json` records the port, health path, invocation path, and
  environment contract.
- `iam-policy.md` lists the DynamoDB state-table permissions and TTL note.
- `github-actions-oidc.yml` shows a GitHub Actions OIDC invocation.
- `forgejo-actions.yml` shows a Forgejo Actions invocation.

Set DynamoDB tables for cold-start-safe AgentCore state:

```sh
AGENTCORE_IDEMPOTENCY_DYNAMODB_TABLE=auto-review-agentcore-idempotency
AGENTCORE_HISTORY_DYNAMODB_TABLE=auto-review-agentcore-history
AGENTCORE_LEARNINGS_DYNAMODB_TABLE=auto-review-agentcore-learnings
```

`LLM_OMIT_TEMPERATURE` (boolean, default `false`; accepts true/false, yes/no,
on/off, 1/0) stops every LLM tier from sending `temperature` on chat requests.
Set it to `true` when any tier points at an OpenAI reasoning model (the
`gpt-5.x` and `gpt-6.x` families and the `o`-series): those models accept only
the default temperature and reject the request, so every review fails without
it. Leave it unset for Ollama and `gpt-4.x` so reviews keep the deterministic
`temperature: 0.0`. An unrecognised value stops the gateway, the AgentCore
runtime and the CLI at startup with an error naming the variable.

Forgejo AgentCore review uses `FORGEJO_BASE_URL`, `AR_FORGEJO_TOKEN`, and
`LLM_BASE_URL`; both modes also honour `LLM_OMIT_TEMPERATURE`. GitHub AgentCore review uses GitHub App credentials:
`GITHUB_API_URL` (optional, defaults to `https://api.github.com`),
`GITHUB_APP_ID`, `GITHUB_APP_PRIVATE_KEY`, and `LLM_BASE_URL`. For GitHub, pass
the repository installation id in each CI invocation payload as
`installation_id`; the runtime exchanges the app JWT for a repository-scoped
installation token before fetching the PR and dispatching review.

Keep the always-on gateway deployment available for Forgejo webhook and chat
use cases. AgentCore is the no-dedicated-server path for CI-triggered semantic
review.

## Nix and NixOS

Build or install the current program:

```sh
nix build git+https://github.com/jwilger/auto_review
nix profile install git+https://github.com/jwilger/auto_review
nix shell git+https://github.com/jwilger/auto_review -c auto-review --help
```

The flake also ships a NixOS module for direct-host deployments and for installing
only the CLI:

```nix
{
  inputs.auto-review.url = "git+https://github.com/jwilger/auto_review";

  outputs = { nixpkgs, auto-review, ... }: {
    nixosConfigurations.reviewer = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        auto-review.nixosModules.default
        {
          services.auto-review.gateway = {
            enable = true;
            environmentFile = "/run/secrets/auto-review-gateway.env";
          };
        }
      ];
    };
  };
}
```

The module's gateway service intentionally sets `AR_GATEWAY_BARE=true`; it is a
systemd/direct-host deployment path with systemd hardening rather than embedded
OCI isolation.

When the gateway is enabled, the module also creates the dedicated
`auto_review` system user and group, runs the service under that account, binds
to `127.0.0.1:8080` by default for a reverse proxy, persists SQLite state under
the systemd `StateDirectory=auto_review`, and applies the same restart,
resource-limit, journald, and hardening baseline as the direct-host systemd unit
below. Keep the configured `environmentFile` out of Git and out of the Nix store;
use `/run/secrets/...` or your NixOS secret manager.

Embedded OCI isolation for NixOS deployments with durable host persistence is
tracked separately; until that lands, this module is the hardened bare/systemd
service path.

To install the CLI without enabling the service:

```nix
{
  imports = [ inputs.auto-review.nixosModules.default ];
  programs.auto-review.enable = true;
}
```

## Git version

Every deployment runs the `git` found on the gateway's `PATH` to clone the
pull request and compute its diff. Use git 2.42 or newer. The local
pull-request diff reads `.gitattributes` from the base branch with git's
`--attr-source` option, which git 2.42 added, so a pull request cannot hide its
own changes by marking them binary (THREAT-MODEL T3a). An older git rejects the
option, and every review then falls back to the host's diff API, which on
GitHub cannot return a diff for pull requests over 300 files without the
per-file patch fallback. Debian 12 (git 2.39) and Ubuntu 22.04 (git 2.34) ship
older versions; install a newer git (for example from backports or Nix) on
those hosts. Check with `git --version` as the service user. The gateway logs a
startup WARN, and `auto-review ops doctor` reports its `git` check as WARN,
when the git it finds is older than 2.42.

## systemd direct-host service

Use this path when you intentionally run the direct binary on a Linux host.
The host's `git` must be 2.42 or newer (see [Git version](#git-version)).

```bash
# Build and install the binary.
nix build .
sudo install -m 0755 result/bin/auto-review /usr/local/bin/auto-review

# Dedicated unprivileged user and state paths.
sudo useradd --system --no-create-home --shell /usr/sbin/nologin auto_review
sudo install -d -m 0700 -o auto_review -g auto_review /var/lib/auto_review
sudo install -d -m 0755 /etc/auto_review

# Secret env file.
sudo install -m 0600 -o root -g root \
  deploy/systemd/auto_review.env.example \
  /etc/auto_review/auto_review.env
sudo $EDITOR /etc/auto_review/auto_review.env

# Unit.
sudo install -m 0644 deploy/systemd/auto_review.service \
  /etc/systemd/system/auto_review.service
sudo systemctl daemon-reload
sudo systemctl enable --now auto_review.service

# Verify.
sudo systemctl status auto_review.service
journalctl -u auto_review.service --since "5m ago"
auto-review ops doctor
```

The example env file sets `AR_GATEWAY_BARE=true` and binds the service to
`127.0.0.1:8080` for a reverse proxy. The unit adds systemd hardening such as
`NoNewPrivileges`, `ProtectSystem=strict`, `PrivateTmp`, `PrivateDevices`,
empty capability sets, and syscall filtering. These controls are defense in
depth around a bare process; they are not equivalent to embedded OCI isolation.

Upgrade a systemd host with the pinned Nix build:

```bash
git -C /opt/auto_review pull
nix build /opt/auto_review -o /tmp/auto-review-result
sudo install -m 0755 /tmp/auto-review-result/bin/auto-review /usr/local/bin/auto-review
sudo systemctl restart auto_review.service
curl -s http://localhost:8080/version
auto-review ops doctor
```

## Kubernetes / Helm

The Helm chart in `deploy/helm` creates a Deployment, Service, optional Ingress,
and Secret for an operator-owned image. Build and publish that image first, then
point the chart at your repository:

```sh
helm install auto-review ./deploy/helm \
  --set image.repository=registry.example.com/auto-review/ar-gateway \
  --set image.tag=latest \
  --set config.forgejoBaseUrl=https://forgejo.example.com \
  --set config.llmBaseUrl=https://api.openai.com \
  --set config.llmReasoningModel=gpt-4o-mini \
  --set secrets.forgejoToken="$AR_FORGEJO_TOKEN" \
  --set secrets.webhookSecret="$WEBHOOK_SECRET" \
  --set secrets.ciReviewToken="$AR_CI_REVIEW_TOKEN" \
  --set secrets.llmApiKey="$LLM_API_KEY" \
  --set ingress.enabled=true \
  --set ingress.hosts[0].host=reviewer.example.com \
  --set ingress.hosts[0].paths[0].path=/ \
  --set ingress.hosts[0].paths[0].pathType=Prefix
```

For production, prefer `secrets.secretRef` pointing at a Secret managed by your
secret-injection tool:

```sh
kubectl create secret generic auto-review-creds \
  --from-literal=AR_FORGEJO_TOKEN=... \
  --from-literal=WEBHOOK_SECRET=... \
  --from-literal=AR_CI_REVIEW_TOKEN=... \
  --from-literal=LLM_API_KEY=...

helm install auto-review ./deploy/helm \
  --set image.repository=registry.example.com/auto-review/ar-gateway \
  --set config.forgejoBaseUrl=https://forgejo.example.com \
  --set config.llmBaseUrl=https://api.openai.com \
  --set secrets.secretRef=auto-review-creds
```

The chart sets `AR_GATEWAY_EXTERNAL_ISOLATION=container` and wires liveness to
`/healthz` and readiness to `/readyz`. Add a PVC or hostPath for the gateway
state directory if you want SQLite learnings, review history, vector snippets,
and webhook dedup state to survive pod replacement.

## Forgejo automatic review

For new repositories, register the signed Forgejo webhook and put this in
`.auto_review.yaml` on the PR's base branch:

```yaml
automatic_review:
  forgejo_trigger: webhook
```

Open, synchronize, reopen, title and description edits, and new PR comments
start admission. Forgejo delivers immediate inline replies through its PR
comment event, the same event used for top-level PR comments. Subscribe to
`pull_request_comment` and `pull_request_review` as well as `pull_request`
and `issue_comment`. For existing hooks, enable the PR comment and PR review
events in Forgejo's webhook settings. A human review submission can publish
pending replies, so it triggers a recheck of the bot's existing threads; it
is not itself treated as a reply. Comments addressed to the bot continue
through the chat command path.

The gateway checks the live PR and the same admission policy for follow-ups,
even when the head SHA has not changed. No CI API is queried unless you add
`required_checks`. Set `allow_drafts: true` to review drafts as well.

On **Forgejo v16 or later**, you can also configure named Actions jobs:

```yaml
automatic_review:
  forgejo_trigger: webhook
  required_checks:
    Test: pass
    Coverage: complete
```

Use the exact job name reported by Forgejo's run-jobs API, including any
matrix suffix, not the workflow name or commit status context. All named jobs
must be present for the exact head and PR. `pass` accepts success or skipped;
`complete` also accepts terminal failures. Unlisted jobs are ignored. A missing
job, inaccessible API, or unsupported server keeps the review waiting. The
gateway publishes a pending status when possible, polls for up to two hours,
and then attempts to replace its own pending status with an error and manual
re-review guidance.

**Migrating:** Existing repositories stay in CI mode until they set
`forgejo_trigger: webhook`. Authenticate and verify your PR webhook, then
**disable the legacy review callback and let any in-flight callback jobs finish
before merging the webhook opt-in** into each target base branch. Remove its
repository secret if nothing else uses it. An authenticated legacy callback is
a no-op once the gateway reads the base branch's webhook opt-in. Disabling the
old callback first matters because, during a config outage, a fresh gateway
cannot distinguish an unreadable opt-in from an existing CI-mode repository.

To go back, set `forgejo_trigger: ci` in the same base-branch config file
and restore the callback job and token. Keep the config file in place for the
switch back: a gateway that has seen the opt-in treats a missing file as
potentially unavailable, not as an explicit rollback. On v11–v15, use CI mode
if you need named prerequisites; ungated webhook mode still works. See the
[Forgejo capabilities audit](./research/forgejo-automatic-review-capabilities.md)
for the API and event details.

## Forgejo Actions semantic-review trigger

`deploy/forgejo-action/action.yml` is a thin gateway client. It does not run the
review locally, call LLM providers, or execute linters; it only authenticates to
`POST /reviews/ci` after your prerequisite jobs pass.

Configure the gateway with `AR_CI_REVIEW_TOKEN`, store the gateway base URL as
an Actions variable such as `AUTO_REVIEW_GATEWAY_URL`, and store the same token
value as the Actions secret `AR_CI_REVIEW_TOKEN`. For this project,
configure those values on `jwilger/auto_review` after repository ownership
changes; a stale or missing token secret reaches the gateway but receives HTTP
401 from `POST /reviews/ci`. Then add a gated job:

```yaml
semantic-review:
  runs-on: docker
  needs: [fmt, clippy, test]
  if: ${{ github.event_name == 'pull_request' }}
  steps:
    - uses: https://github.com/jwilger/auto_review/deploy/forgejo-action@main
      with:
        gateway-url: https://reviewer.example.com
        action-token: ${{ secrets.AR_CI_REVIEW_TOKEN }}
        owner: ${{ github.repository_owner }}
        repo: ${{ github.event.repository.name }}
        pr-number: ${{ github.event.pull_request.number }}
        head-sha: ${{ github.event.pull_request.head.sha }}
```

Forked PRs do not receive repository secrets. Do not use a privileged target-style
workflow that checks out or executes untrusted fork code with secrets.

## GitHub App provider

The gateway serves GitHub repositories when `GITHUB_APP_ID`,
`GITHUB_APP_PRIVATE_KEY`, and `GITHUB_WEBHOOK_SECRET` are set; Forgejo settings
then become optional. Point the GitHub App webhook at
`https://reviewer.example.com/webhooks/github` and subscribe to **Pull request**
events for automatic review, no workflow required. For Helm, set
`config.githubAppId` and the `secrets.githubAppPrivateKey` /
`secrets.githubWebhookSecret` values (or `secrets.secretRef`). App permissions,
events, and migration steps are in
[GitHub repositories](./GITHUB.md).

### Comment editing permissions

The bot can edit comments it posted earlier (for example a persistent
summary or an "addressed" acknowledgement). On Forgejo this needs a bot
token with the `write:issue` scope; on GitHub it needs the App's
**Issues: Read and write** and **Pull requests: Read and write**
permissions. Both are already part of the token scopes in
[QUICKSTART.md](./QUICKSTART.md) and the App permissions in
[GITHUB.md](./GITHUB.md), so existing deployments need no change.

## Repository host versions

auto_review probes each Forgejo server's version once per client
(`GET /api/v1/version`) and enables review-thread features the server supports.
GitHub supports all of them. The gateway uses its startup bot identity
(`AR_BOT_LOGIN` or `GITHUB_BOT_LOGIN`, or their defaults) to recognise its own
reviews and comments; the AgentCore runtime looks the login up through
`GET /api/v1/user` on Forgejo or `GET /app` on GitHub. A Forgejo bot token
therefore needs read access to `GET /api/v1/user` unless `AR_BOT_LOGIN` is set,
which overrides the lookup for hosts the gateway builds.

| Host | multi-line comments | suggestion blocks | thread replies | resolve threads |
|---|---|---|---|---|
| Forgejo ≤15 (including legacy `1.x` numbering) | no | no | no | no |
| Forgejo 16, 17 | yes | no | no | no |
| Forgejo ≥18 | yes | yes | yes | yes |
| GitHub | yes | yes | yes | yes |

On Forgejo v11–v17, suggested changes appear as plain code blocks, and
addressed findings are marked by editing the original comment instead of
replying to and resolving the thread. If the version probe fails (the server
is unreachable, returns an HTTP error or a malformed body, or does not answer
within 10 seconds), auto_review logs a warning, uses none of the optional
features for that call, and probes again on the next one. If the probe returns
an unrecognised version string, auto_review logs a warning and uses none of the
optional features until it restarts. A successful probe is kept for the life of
the process, so restart the service after upgrading Forgejo to pick up new
capabilities.

## Prometheus and Grafana

Prometheus rules ship at `deploy/prometheus/auto_review.rules.yaml`. Install them
alongside a scrape job:

```yaml
rule_files:
  - /etc/prometheus/auto_review.rules.yaml

scrape_configs:
  - job_name: auto_review
    metrics_path: /metrics
    static_configs:
      - targets: ["reviewer.example.com:8080"]
```

The rules include recording rules for success rate, p95 latency, and chat command
rate, plus conservative alerts for signature failures, payload decode failures,
low success rate, poller stalls, review latency, and per-class Forgejo/LLM
failure spikes.

Import `deploy/grafana/auto_review.dashboard.json` into Grafana and select your
Prometheus data source for `DS_PROMETHEUS`. Install the Prometheus rules for the
lightest dashboard queries.

## Forgejo runner Nix cache

For this repository's own Forgejo Actions runners, a persistent `/nix` volume can
cut cold `nix flake check` runs substantially. Configure the runner host's
`act_runner.yaml`:

```yaml
container:
  valid_volumes:
    - /var/cache/forgejo-runner-nix
  options: -v /var/cache/forgejo-runner-nix:/nix
```

Then create the directory and restart the runner:

```bash
sudo install -d -m 0755 /var/cache/forgejo-runner-nix
sudo systemctl restart forgejo-runner
```

This cache is shared by every job on that runner. Use a dedicated runner if you
accept untrusted PRs from other repositories and do not want them sharing the Nix
store cache.
