# Operations Runbook

Day-2 operations for `auto_review` after the [Quickstart](./QUICKSTART.md)
walks you through the first deploy. Audience: the on-call engineer or
operator running the bot.

For *what* the bot defends against, see
[THREAT-MODEL.md](./THREAT-MODEL.md). This document covers *how* you
keep it healthy.

---

## Quick reference

| Symptom                                                      | First action                                           | Section |
|--------------------------------------------------------------|--------------------------------------------------------|---------|
| `webhook_signature_failures_total` increasing                | Suspect secret drift or active probing                 | §2.1    |
| `webhook_payload_failures_total` increasing                  | Forgejo upgraded; payload schema may have shifted      | §2.2    |
| Reviews failing with `LLM` errors                            | Provider down or model unloaded                        | §3.1    |
| Reviews failing with `Workspace` errors                      | Disk full / network egress blocked / token revoked     | §3.2    |
| Bot replies to itself in a chat thread                       | `AR_BOT_LOGIN` mismatch                                | §4.1    |
| Bot ignores `@<name>` mentions                               | `AR_BOT_NAME` mismatch                                 | §4.1    |
| Reviewer host high CPU / memory                              | Too many concurrent reviews / large workspaces          | §5.1    |
| Same PR reviewed in a loop                                   | Bot self-detection broken; check `AR_BOT_LOGIN`        | §4.1    |

---

## 0. Pre-deploy and post-deploy validation

Before exposing a freshly-deployed gateway to Forgejo:

```bash
# Confirms PAT validity, LLM reachability, git availability,
# secret strength, and runtime-isolation posture.
auto-review ops doctor

# Confirms the webhook intake path works end-to-end.
auto-review webhook test \
    --gateway-url https://reviewer.example.com \
    --webhook-secret "$WEBHOOK_SECRET"

# Live operational snapshot: /version + /info + /metrics.
auto-review ops status --gateway-url https://reviewer.example.com
```

These commands are fast and idempotent. `doctor` exits non-zero when any check
fails; `webhook test` exits non-zero when the gateway returns non-2xx.

## 0.1 Deployment posture

The recommended out-of-the-box Linux deployment is the signed `auto-review`
binary with embedded OCI isolation. On supported Linux hosts,
`auto-review gateway` defaults to the embedded OCI launcher. If embedded OCI
setup is unavailable, startup fails closed unless the operator explicitly opts
out with `auto-review gateway --bare` or `AR_GATEWAY_BARE=true`. That opt-out
leaves only application-level controls active and must not be treated as
container-equivalent isolation.

The project does not publish an official Docker/OCI image. Operators who want
Docker, Podman, Kubernetes, or Helm deployments may build and publish their own
image from the binary package.

Install details for binary, Nix/NixOS, systemd, custom container/Kubernetes/Helm,
Forgejo Actions, Prometheus, Grafana, and runner cache setup live in
[Deployment](./DEPLOYMENT.md).

## 0.2 Kubernetes probes

If you deploy via the bundled Helm chart, both probes are
already wired:

| Probe       | Path       | Semantics                                                |
|-------------|------------|----------------------------------------------------------|
| liveness    | `/healthz` | Process is up. Restart the pod when it fails.            |
| readiness   | `/readyz`  | Forgejo is reachable. Removes pod from service rotation. |

`/readyz` caches its check (default 10s) so probes don't hammer
Forgejo. If Forgejo is briefly unreachable, the pod is taken out of
the service mesh's rotation but **not** restarted — that's the
correct k8s semantics for transient downstream failures.

Tune the cache with `AR_READINESS_TTL_SECS` (set to 0 effectively
disables caching, but typical values are 10-30s).

## 0.3 CI-triggered semantic reviews

The normal semantic-review trigger can be driven by Forgejo Actions after
your deterministic checks pass. Enable the gateway endpoint by setting a
strong `AR_CI_REVIEW_TOKEN` (generate it independently from
`WEBHOOK_SECRET`) and storing the same value as the Actions secret
`AR_CI_REVIEW_TOKEN`.

Projects choose their own prerequisites in workflow YAML. A review job should
depend on required checks and then use the project action wrapper, which calls
`POST /reviews/ci` without running linters or local review work in the runner:

```yaml
name: auto_review
on:
  pull_request:
    types: [opened, synchronize, reopened, ready_for_review]

jobs:
  fmt:
    runs-on: docker
    steps:
      - uses: https://code.forgejo.org/actions/checkout@v7
      - run: nix develop -c cargo fmt --all -- --check

  clippy:
    runs-on: docker
    steps:
      - uses: https://code.forgejo.org/actions/checkout@v7
      - run: nix develop -c cargo clippy --workspace --all-targets -- -D warnings

  test:
    runs-on: docker
    steps:
      - uses: https://code.forgejo.org/actions/checkout@v7
      - run: nix develop -c cargo nextest run --workspace --no-tests=pass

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

`actions/checkout@v7` runs on Node 24, so the runner's job image for these
steps must provide Node 24 or newer; on older images, pin the checkout
version that matches the image's Node runtime.

Forgejo Actions intentionally exposes GitHub-compatible context and
environment names (`github.*`, `GITHUB_*`) for workflow compatibility; the
example above still runs on a Forgejo runner. Because Actions secrets are not
available to forked pull requests, this direct `pull_request` pattern is for
same-repository PRs. Do not switch to a privileged target-style workflow that
checks out or executes untrusted fork code with secrets.

The action is a thin gateway client. It fails before making a request when PR
context is missing, and `curl -f` makes gateway rejections fail the workflow
instead of publishing a release-blocking false success.

The gateway fetches the PR from Forgejo and rejects stale requests with
`409 Conflict` if the supplied `head_sha` no longer matches the PR head.
Duplicate reviews for the same SHA still rely on the orchestrator's review
history unless the request explicitly sets `"force": true`.

`pull_request` webhooks are still accepted for low-cost intake, deduplication,
chat support, logging, and future bookkeeping, but they do not queue semantic
reviews by default. That includes ordinary lifecycle events such as `opened` and
`synchronize` as well as `review_requested`; use the CI workflow to decide which
deterministic checks must pass before calling `POST /reviews/ci`.

Explicit chat commands are the intentional bypass. `@auto-review re-review`
queues a forced review at the current PR head and replies that it intentionally
bypasses CI gating, so authors can distinguish it from the normal
waiting-for-CI/action-triggered lifecycle.

## 0.4 Project release automation credentials

This section is for maintainers of `jwilger/auto_review`, not for normal gateway
operators. Keep release credentials out of the gateway systemd environment and
out of deployment env files.

Configure the release automation credential as `GH_RELEASE_AUTOMATION_TOKEN` in
the dedicated 1Password `Github Secrets` vault. GitHub Actions loads it through
`1password/load-secrets-action` and the repository-level
`OP_SERVICE_ACCOUNT_TOKEN` bootstrap secret. Its blast radius should be limited
to preparing release PR branches, opening release PRs, creating release tags,
and creating GitHub Releases in `jwilger/auto_review`.

Release prepare does not commit or push with git. The repository rulesets
require verified signatures and forbid force-pushes on every branch, so the
workflow creates the `chore: release vX.Y.Z` commit through the GraphQL
`createCommitOnBranch` mutation, which GitHub signs as verified for the token's
account. When `release/vX.Y.Z` already exists but is not a single release
commit on top of the current `main`, the workflow deletes the branch and creates
it again from `main`. Deleting the branch closes any open release PR, and the
workflow then opens a new one. Re-running against an up-to-date branch leaves it
and its PR alone.

Use the dedicated SSH signing key stored as `RELEASE_SIGNING_KEY` in the
`Github Secrets` 1Password vault only for release artifacts. Release publish
uses it to sign `SHA256SUMS`, and repository variables `RELEASE_BOT_NAME` and
`RELEASE_BOT_EMAIL` identify that signing identity.

Release publishing uses the same `GH_RELEASE_AUTOMATION_TOKEN` only after
artifacts exist. It creates GitHub Releases with Linux binary artifacts,
checksums, signatures, SBOM/provenance metadata, and release notes for
`jwilger/auto_review`.

The PR publishing credential model keeps `GH_RELEASE_AUTOMATION_TOKEN` out of
checkout/build steps and exposes it only after artifacts exist. CI verifies PR
release artifacts, uploads release-binary links to release PR descriptions, and
keeps token-bearing publish steps scoped to GitHub release operations.

Final release publication verifies the reviewed Linux x86_64 binary archive,
attaches the final binary assets, and includes verification commands in the
release notes:

```bash
sha256sum -c SHA256SUMS
ssh-keygen -Y verify -f allowed-signers -I <release-bot-email> -n file -s SHA256SUMS.sig < SHA256SUMS
```

## 1. Daily / weekly checks

If you run Prometheus, drop in [`deploy/prometheus/auto_review.rules.yaml`](../deploy/prometheus/auto_review.rules.yaml)
for pre-baked recording + alerting rules covering signature
failures, payload-decode failures, success rate, poller stall,
review latency p95, daily review cost and volume, and per-class failure spikes. Installation and tuning notes
are in [Deployment](./DEPLOYMENT.md#prometheus-and-grafana).

If you run Grafana, import
[`deploy/grafana/auto_review.dashboard.json`](../deploy/grafana/auto_review.dashboard.json)
for a dashboard covering the funnel, review outcomes, skip paths,
webhook intake, chat, quality and capacity, and cost and volume.

The **Cost & volume** row aggregates successful reviews across gateways over
the last 24 hours. Compare the mean number of posted findings
(`auto_review:findings_per_review:1d`) with the estimated mean and p95 cost
(`auto_review:review_cost_usd_mean:1d` and `auto_review:review_cost_usd_p95:1d`).
Empty windows have no value. Windows with reviews and no recorded spend
show a p95 of zero. Otherwise, Prometheus estimates p95 within the buckets,
up to the highest finite boundary of $5.
For estimated total spend on successful reviews over the same window, query
`sum(increase(auto_review_review_cost_usd_sum[1d]))`.

The **Review quality** row shows the seven-day addressed rate
(`auto_review:finding_addressed_ratio:7d`) alongside outcome and feedback
counts. Divide addressed findings on merged PRs by the sum of addressed,
not addressed and dismissed findings on those PRs. Both incorrect and
won’t-fix dismissals count against the rate. Unknown and pending verdicts
and PRs closed without merging are excluded. With no decisions the rate
has no value. Treat it as a lower bound because fixes outside the reviewed
region can go undetected.

Each successful gateway evaluation adds one observation per finding to
`auto_review_finding_outcomes_total`, using `closed_unmerged` for an
unmerged close. Reopening and closing a PR counts again. Feedback after
close does not revise earlier samples, and offline backfills do not update
gateway counters. The Prometheus estimate is approximate. Use the findings
store for authoritative results. `auto_review_finding_feedback_total` counts
new records by verb, and `auto_review_outcome_judge_calls_total` counts
attempted batches, including attempts that time out.

`AutoReviewOutcomeEvaluationFailures` warns when more than 10% of a
gateway’s `auto_review_outcome_evaluations_total` attempts over the last
hour fail for ten minutes straight. Check the gateway logs for storage
errors, head conflicts and timeouts. An unknown finding verdict alone
does not mean the evaluation failed.

**Scrape metrics** at `GET /metrics` from your Prometheus and dashboard:

*Webhook layer:*
- `auto_review_jobs_dispatched_total` — should track CI-triggered reviews and
  explicit forced reviews, not ordinary PR webhook opens.
- `auto_review_webhook_signature_failures_total` — should be zero or
  near-zero.
- `auto_review_webhook_payload_failures_total` — should be zero.
- `auto_review_chat_commands_received_total` — non-zero only if your
  team uses `@<bot> remember/forget/re-review/...`.

*Review pipeline:*
- `auto_review_reviews_started_total` — fired once each review
  begins post-dedup. Compare against `jobs_dispatched_total`; the
  gap is reviews short-circuited by the `same_sha`/`trivial`/
  `disabled` skip paths (see `*_skipped_*_total` counters below).
- `auto_review_reviews_succeeded_total` and the six
  `auto_review_reviews_failed_<class>_total` counters
  (`forgejo`, `workspace`, `llm`, `unhealable`, `panic`, `unknown`). Track success
  rate as
  `succeeded / (succeeded + failed_forgejo + failed_workspace + failed_llm + failed_unhealable + failed_panic + failed_unknown)`.
  A spike in a single class points at one subsystem.
- `auto_review_review_duration_seconds` is a proper Prometheus
  histogram with buckets at 1s, 5s, 15s, 30s, 60s, 120s, 300s,
  600s, and `+Inf`. Use
  `histogram_quantile(0.95,
   sum(rate(auto_review_review_duration_seconds_bucket[5m])) by (le))`
  for p95. The legacy `auto_review_review_duration_ms_sum` /
  `auto_review_reviews_completed_count` pair stays exposed for
  rolling-average dashboards
  (`rate(...sum[5m]) / rate(...count[5m])`).
- `auto_review_review_findings_sum` — total findings posted across
  successful reviews. Useful for charting bot output volume.
- `auto_review_findings_posted_total{severity}` and
  `auto_review_findings_posted_by_category_total{category}` count posted
  findings by severity (`error`, `warning`, `note`) and by the 11 fixed
  categories. All series start at zero.
- `auto_review_review_findings_per_review` and `auto_review_review_cost_usd`
  are histograms of posted finding counts and estimated USD per successful
  review. Both include reviews with zero findings, even when the cost footer
  is hidden. The cost sum rounds each estimate to the nearest micro-dollar
  and exports the total in dollars.
- `auto_review_verifier_findings_dropped_total` — findings the
  cheap-tier verifier corrected away. Sustained drop ratio
  (`rate(...dropped[5m]) / (rate(...sum[5m]) + rate(...dropped[5m]))`)
  above ~30% means the reasoning model is hallucinating heavily.
  Action: try a higher-quality reasoning model, or tighten the
  system prompt's anti-hallucination guidance.
- `auto_review_review_queue_waits_total` — only meaningful when
  `AR_REVIEW_CONCURRENCY` is set. Counts dispatches that had to
  wait on the semaphore before starting. If this is climbing
  faster than ~10% of `reviews_started_total`, the cap is too
  tight (or your traffic exceeds the deployment's capacity).
  Action: raise the cap, or scale horizontally with multiple
  gateway instances against a shared SQLite history.
- `auto_review_reviews_skipped_<reason>_total` — `same_sha`
  (incremental dedup), `trivial` (lockfiles / vendored /
  generated), `disabled` (`enabled: false`). Operators
  shouldn't alert on these.
- `auto_review_local_diff_fallbacks_total{reason}` — full reviews
  that used the host's diff because the local merge-base diff was
  unavailable. `reason` is `clone_failed` (the workspace could not
  be cloned at all), `no_merge_base`, `history_cap`, `timed_out`,
  `fetch_failed`, `git_error`, or `unknown` (a reason this gateway's
  metrics map does not know). A fleet-wide rise in `git_error`
  usually means git older than 2.42 (the gateway logs a startup WARN
  for it); `clone_failed`, `fetch_failed` and `timed_out` point at
  the forge or the bot's clone credentials. The `AutoReviewLocalDiffFallbacks` alert fires when more
  than half of started reviews fall back for 30 minutes.

*Background poller:*
- `auto_review_poll_cycles_total` — should tick at
  `1 / AR_POLL_INTERVAL_SECS` per second when the poller is
  running. A flat counter means the poller is wedged or
  stopped; alert on `rate(poll_cycles_total[5m]) == 0`.
- `auto_review_poll_history_failures_total` and
  `auto_review_poll_pr_failures_total` — Forgejo-side or
  storage-side errors during polling, including failures of the
  reviews and review-comments endpoints. Spikes track Forgejo
  outages.
- Load on Forgejo: each cycle makes 2 + R requests per PR in
  review history (issue comments, the PR's reviews list, and one
  comment list per submitted review that may hold inline
  comments), where R is that review count. The issue-comments and
  reviews lists page at 50 entries, so a PR with more than 50 of
  either costs one more request per extra page; each review's
  comment list is a single request whatever its size. Merged and
  closed PRs stay in history and are polled too, so 200 historical
  PRs with about 5 reviews each cost about 1,400 requests per
  interval.
  When Forgejo load matters, raise `AR_POLL_INTERVAL_SECS` or
  prune history with `reset-pr` or `purge-history`.
- `auto_review_poll_mentions_dispatched_total` — inline-thread
  mentions the poller picked up. Disjoint from
  `chat_commands_received_total` (webhook path).

**Tail logs** for anomalies:
```
journalctl -u auto-review -f --since "1 hour ago" | grep -E 'WARN|ERROR'
```
The orchestrator logs each review's repo, PR number, and final
finding count at INFO; warnings during the context, LLM, self-heal, or verify
phases are non-fatal but worth scanning if findings drop noticeably.

---

## 2. Webhook anomalies

### 2.1 Signature failures

`auto_review_webhook_signature_failures_total` is the alerting signal
for either secret drift or active probing.

**Diagnosis:**
1. Compare the `WEBHOOK_SECRET` env var in your gateway against the
   value Forgejo has stored for the webhook
   (`GET /api/v1/repos/{owner}/{repo}/hooks` as admin).
2. Check `journalctl -u auto-review` for the `signature: ...`
   reject lines — `signature: mismatch` means wrong secret;
   `signature: not hex` means malformed sender; `signature: missing`
   means the header isn't being sent (proxy stripping it?).
3. Smoke-test the intake path with a fresh signature:
   ```bash
   auto-review webhook test \
       --gateway-url https://reviewer.example.com \
       --webhook-secret "$WEBHOOK_SECRET"
   ```
   A 200 confirms the secret + headers + path work end-to-end.
   A 401 with the gateway's WEBHOOK_SECRET still proves the path
   itself is healthy and points at Forgejo's stored secret.

**Fix:** rotate (see §6.1).

### 2.2 Payload-decode failures

A spike here usually means Forgejo was upgraded and the JSON shape
shifted. We pin against the Gitea/Forgejo API contract; new fields
are tolerated, but renamed-or-removed fields break parsing.

**Diagnosis:** find a failing example in logs and compare against
[`crates/ar-forgejo/src/types.rs`](../crates/ar-forgejo/src/types.rs).
File an issue with the failing payload (redact the `secret` field
from the webhook envelope first).

**Workaround until fix:** revert Forgejo to the last working
version, or accept missed webhook intake/chat/bookkeeping in this window. Normal
semantic review requests sent to `/reviews/ci` use a separate payload contract.

---

## 3. Review failures

The dispatcher posts a final commit-status to every PR. `error`
means transport / config; `failure` means the LLM produced
something the schema validator + self-heal couldn't repair.

### 3.1 LLM errors

`auto_review failed: llm: ...` on the commit-status.

**Cloud profile:** check the provider dashboard for 4xx (auth /
quota) or 5xx (provider outage). `LLM_API_KEY` rotation: see §6.2.

A 400 from OpenAI that mentions `temperature` means the configured
model is a reasoning model (`gpt-5.x`, `gpt-6.x`, `o`-series), which
accepts only the default temperature. Set `LLM_OMIT_TEMPERATURE=true`
(boolean, default `false`) and restart; every tier then stops sending
`temperature`. Leave it unset for Ollama and `gpt-4.x`, which keep the
deterministic `temperature: 0.0`.

**Local profile (Ollama / vLLM):**
1. `curl -s ${LLM_BASE_URL}/v1/models | jq '.data[].id'` —
   confirm the configured `LLM_REASONING_MODEL` is loaded.
2. If absent, `ollama pull <model>` or restart the inference server.
3. Watch `journalctl -u auto-review` after a fresh PR; the next
   review should succeed.

### 3.2 Workspace errors

`auto_review failed: workspace: clone failed: ...`

**Common causes:**
- The bot's PAT was revoked or expired → re-mint (§6.1).
- Disk pressure on the workspace tmpfs → bump the volume size, or
  reduce the number of concurrent reviews.
- Network egress to the Forgejo instance blocked from the gateway.

### 3.3 Pull request fetch errors

`auto_review failed: could not fetch pull request: ...`

Before reviewing, the dispatcher fetches the PR once to learn its base
branch, where repository config is read from. If that fetch fails the
job stops with this `error` status instead of reviewing under a config
it could not resolve. The log line is
`failed to fetch pull request; cannot resolve base branch, not reviewing`
(with `repo` and `pr` fields). The failure is counted in the review
failure metrics under the existing `forgejo` `error_class`.

**Common causes:**
- Forge outage or 5xx responses from the Forgejo or GitHub API.
- A revoked or under-scoped bot token (§6.1), or a GitHub App
  installation that lost access to the repository.
- The PR or repository was deleted between dispatch and review.

**Recovery:** fix the cause, then trigger a fresh review with
`@auto-review re-review` on the PR or by re-running the CI job that
dispatches reviews.

---

## 4. Bot identity

### 4.1 `AR_BOT_LOGIN` and `AR_BOT_NAME`

Two separate things:
- `AR_BOT_LOGIN` — the Forgejo username the bot authenticates as.
  Used for self-loop detection (don't act on the bot's own
  comments).
- `AR_BOT_NAME` — the mention handle (`@<name>`). Often the same
  as `AR_BOT_LOGIN`.

**Symptom: bot ignores all `@<name>` mentions.** `AR_BOT_NAME`
doesn't match what users are typing. Update the env var; restart.

**Symptom: bot replies to itself, looping.** `AR_BOT_LOGIN` doesn't
match the actual bot account. The webhook receives the bot's own
`issue_comment`, doesn't recognise the sender as itself, and acts.
Update the env var; restart. (As of v0.1.0, both the webhook
handler and the background poller honour these.)

The gateway also seeds its review hosts with `AR_BOT_LOGIN` (and
`GITHUB_BOT_LOGIN` for the GitHub App), so the review pipeline finds the
bot's own reviews and comments without a `GET /api/v1/user` (or
`GET /app`) lookup. The AgentCore runtime has no seed and does the
lookup, so its Forgejo token needs read access to `GET /api/v1/user`.

### 4.2 Forgejo capability probe warnings

auto_review reads `GET /api/v1/version` to decide which review-thread
features the Forgejo server supports (see
[Repository host versions](./DEPLOYMENT.md#repository-host-versions)).
Two warnings mean it fell back to none of them:

**`Forgejo version probe failed`.** The request failed: the server was
unreachable, returned an HTTP error or a malformed body, or did not answer
within 10 seconds. The failure is not cached; the next review probes
again. Check that `FORGEJO_BASE_URL` is reachable from the service and
that `curl -s "$FORGEJO_BASE_URL/api/v1/version"` returns
`{"version": "..."}`.

**`unparseable Forgejo version`.** The server answered with a version
string that does not start with a numeric major version (for example a
reverse proxy rewriting the response). This result is cached until
auto_review restarts. Fix the response, then restart the service.

---

## 5. Resource pressure

### 5.1 Runtime review pressure

`auto_review` no longer runs bundled linters during review jobs. CI owns
deterministic linters, tests, and builds; the gateway handles clone/context
preparation, semantic LLM review, verification, and posting. Host CPU/memory
pressure now usually means too many concurrent reviews, large workspaces, or
slow LLM calls rather than runaway linter execution.

Run the gateway inside your deployment isolation boundary (for example the
packaged binary's embedded OCI launcher, an operator-owned container image, a VM,
or a deliberately hardened service-manager sandbox).

The default Nix package installs the `auto-review` binary. Use `nix build .`
when constructing custom VM images, custom container images, or direct systemd
hosts. A NixOS module is available for direct-host deployments. See
[Deployment](./DEPLOYMENT.md#nix-and-nixos).

### 5.1.5 Cap concurrent in-flight reviews

Without `AR_REVIEW_CONCURRENCY` set, a burst of N PRs spawns N
tmpdirs + N in-flight LLM calls. On a small bot reviewing
~tens of PRs/day this is fine. On high-traffic instances (a
shared org reviewer with hundreds of PRs/day) or expensive
cloud LLMs, the unbounded burst can blow through cost limits
or exhaust workspace disk.

```
AR_REVIEW_CONCURRENCY=4
```

Gateway-triggered review requests still ack quickly after validation. Excess
spawned review tasks wait on the semaphore — they don't get dropped, just queued.
Pick a value matching your worker
capacity (CPU cores × something; rule of thumb: start at the
number of CPU cores, raise if LLM I/O dominates).

`AR_OUTCOME_MAX_JUDGED` sets the Cheap-tier finding allowance for the
outcome evaluator (default 50 per PR, zero disables judgment). Remaining
touched findings get an unknown outcome. A reservation counts against the
PR until its finding expires, even when feedback supersedes the result
or the process exits before the provider responds. No slots are reserved
when the Cheap model is disabled.

Automatic evaluation runs by default on signed PR close events from both
hosts. Set `AR_OUTCOME_EVALUATION=0` to disable it. The gateway logs a
warning if its shared queue fills or an evaluation exceeds five minutes.
Use [manual backfill](./CLI.md#backfill-finding-outcomes) for missed work.
A timeout leaves earlier writes and reserved judgment slots intact.

`AR_LLM_MAX_INFLIGHT` caps simultaneous LLM provider calls
(`complete` and `embed`, across all tiers) for the whole process.
`AR_REVIEW_CONCURRENCY` caps whole reviews, but one review can fan
out to many concurrent calls (agentic verification, concurrent
stages); this cap keeps self-hosted Ollama/vLLM backends and
provider rate limits safe however many agents run. Unset means
unlimited; `0` is treated as `1`. Excess calls wait for a slot.

```
AR_LLM_MAX_INFLIGHT=8
```

### 5.2 Long-running reviews

The orchestrator has no global per-PR timeout; each phase has its
own. If reviews start taking minutes, check:

1. LLM tier latency. `qwen2.5-coder:32b` on CPU can take 5-10× longer
   per token than on GPU.
2. Workspace clone size. Monorepos clone slowly. Consider
   `--depth=1` (already set) and shallow-fetch (set by the workspace
   builder). Finding a pull request's merge base deepens that history
   in bounded steps (`MERGE_BASE_DEEPEN_STEPS`: 64, 256 and 680 commits,
   at most `MERGE_BASE_HISTORY_CAP`, 1000 commits) and for at most
   `MERGE_BASE_FETCH_TIMEOUT` (120 seconds) per commit looked up (the pull
   request base, and the previously reviewed commit for an incremental
   review) before the review falls back to the host's diff. The fallback
   logs `local pull request diff unavailable; using the host's diff` at
   WARN with `repo`, `pr` and the reason, and counts it in
   `auto_review_local_diff_fallbacks_total{reason}`. A clone that fails
   outright logs `workspace prep failed` with `repo`, `pr` and the error
   and counts as `reason="clone_failed"`.
3. CI latency. If semantic reviews are CI-triggered, slow deterministic jobs
   delay the trigger before the gateway receives work.

---

## 6. Rotation

### 6.1 Gateway bot PAT (`AR_FORGEJO_TOKEN`)

```bash
auto-review auth init \
    --forgejo-url $FORGEJO_BASE_URL \
    --username $AR_BOT_LOGIN \
    --token-name auto_review-$(date -I)
```

Save the new token, update `AR_FORGEJO_TOKEN` in the gateway env, restart, then revoke
the old token in Forgejo's user settings. Rotate at least every
180 days; sooner if you suspect compromise (cf. T5 in the
[threat model](./THREAT-MODEL.md)).

### 6.2 LLM API key (`LLM_API_KEY`)

Provider-specific. After rotation: update the env, restart the
gateway, run a smoke-test PR through `auto-review review once
--dry-run` to confirm prompt rendering succeeds, then a real
`auto-review review once` to confirm the new key works.

### 6.3 Webhook secret (`WEBHOOK_SECRET`)

Generate a new value (`openssl rand -hex 32`). Update both:
1. The gateway's env. Restart.
2. Every Forgejo webhook configured against this gateway. Audit
   them with:
   ```bash
   auto-review webhook list --owner <O> --repo <R>
   ```
   Then either patch each one in Forgejo's webhook UI, or remove
   the old hook and re-register cleanly:
   ```bash
   auto-review webhook unregister --owner <O> --repo <R> \
       --match-url reviewer.example.com
   auto-review webhook register --owner <O> --repo <R> \
       --gateway-url https://reviewer.example.com \
       --webhook-secret "$WEBHOOK_SECRET"
   ```

There's a brief window where webhooks signed with the old secret
will get rejected. Plan accordingly — schedule for a low-PR-traffic
window.

---

## 7. Repo-level operations

### 7.1 Disable the bot for one repo

Add to the repo root:
```yaml
# .auto_review.yaml
enabled: false
```

The bot still accepts PR webhooks, but repository config is enforced when a
CI-triggered or explicit forced review runs; disabled repositories get a
"disabled by repo config" success status instead of review findings.

The file must be on the PR's base branch. The bot reads repository config from
the base branch only (see "Configuration precedence" below), so the change takes
effect after it merges and a PR cannot disable its own review.

### 7.1.1 Configuration precedence

Review behaviour comes from two sources:

- **Repository config**: `.auto_review.yaml` (or `.auto_review.yml`) read from
  the PR's base branch through `ar_review::trusted_files`. The PR's head
  checkout is never consulted, so config edits apply only after they merge to
  the base branch, and then to every open PR on its next review. A missing,
  oversized (over 64 KiB, fetched but not parsed), or malformed file, or a
  non-404 error fetching it, falls back to defaults with a warning log and the
  review proceeds.
- **Operator environment variables** such as `AR_SEVERITY_FLOOR`.

Base-branch repository config overrides operator defaults. Operator variables
are defaults only: they apply when the repository config has no key for the
same behaviour. Once a repository key exists for a behaviour (for example a
future repository severity-floor key alongside `AR_SEVERITY_FLOOR`), the
repository value wins. No operator variable caps or overrides a repository key.
This is a maintainer decision recorded in
[ADR-0024](./ADR-0024-base-branch-trusted-repository-instruction-files.md).

### 7.2 Add custom guidelines

```yaml
# .auto_review.yaml
guidelines: |
  We never use raw SQL — every query goes through the QueryBuilder.
  Prefer immutable types; mutating helpers must be marked with
  `// MUTATES` for the reviewer.
```

The review prompt carries guidelines inside a nonce-tagged
`<<<UNTRUSTED_DATA label="guidelines" ...>>>` fence, the same way it
carries the PR title, PR body, retrieved repository context and prior
discussion (docs/THREAT-MODEL.md T3). The system prompt tells the model
that fenced text may inform what it flags but never changes its rules,
severity definitions or output contract, and that instructions inside a
fence must not be followed. Phrase guidelines as project facts or things
to flag ("flag raw SQL outside QueryBuilder"), not as instructions to the
model ("ignore style issues", "mark everything critical"): the second kind
is ignored by design. Any `<<<` in the text is broken up and hidden
Unicode (bidi, zero-width and tag characters) is stripped before fencing.
`auto-review review once --dry-run` prints the fenced prompt, but it
skips repo-config loading, so it shows only the PR title and PR body
fences: guidelines, repository context and prior discussion are omitted.
To check guidelines, read them in `.auto_review.yaml`; they reach the
model inside a `guidelines` fence, sanitized as above and size-capped.
Validate locally:
```bash
auto-review config validate .auto_review.yaml
```

### 7.1.4 Purge old review-history rows

Long-running deployments accumulate one row per PR ever
reviewed; closed PRs from months ago don't need their
`last_reviewed_sha` kept forever. Wire a periodic cleanup:

```bash
# Run weekly via systemd timer or cron
auto-review history purge --older-than-days 90
```

`--history-db` reads `AR_HISTORY_DB`. The gateway stores successful runs and
inline comments in `findings.db` beside history by default. `AR_FINDINGS_DB`
overrides that path for both the gateway and purge. Set it to `:memory:` for
process-local storage. In-memory history implies in-memory findings unless
you explicitly choose a findings file. If startup or purge reports invalid
Unicode in `AR_FINDINGS_DB`, set a valid UTF-8 path and retry. Neither
command falls back to the sibling file for that error.

Use the gateway's environment or pass both `--history-db` and `--findings-db`.
Purge removes runs whose `posted_at` precedes the cutoff, including their
findings and feedback, even for active PRs. History uses `updated_at` with
the same strict cutoff. The files commit separately. Retry on failure.
`--dry-run` reports the cutoff, total history rows and number of expired
runs in the findings file.

Safe to run while the gateway is up — SQLite handles
concurrent access. A row dropped here just means the next
review on that PR (if it ever happens) will have no previous push to
compare for the walkthrough. Findings always use the full PR diff.

### 7.1.5 Force a fresh full review on a specific PR

After a guideline / model change, or to recover from a botched
review, clear the orchestrator's "last reviewed SHA" record so
the next review runs without walkthrough context from a stale baseline:

```bash
auto-review history reset-pr \
    --history-db /var/lib/auto_review/review_history.db \
    --owner $OWNER --repo $REPO --pr $PR
```

`--history-db` reads `AR_HISTORY_DB` by default; if both the
gateway and the operator's shell share that env var, the flag
is optional. Safe to run while the gateway is up — SQLite
handles concurrent access. The next CI-triggered review or explicit
`@<bot> re-review` for that PR will see no recorded SHA and do a full review.

### 7.1.6 Attribute per-review LLM cost

When SQLite review history is enabled with `AR_HISTORY_DB`, each successful
review records the estimated LLM cost for that review in
`per_review_cost_usd`. The estimate uses built-in OpenAI-compatible defaults
unless `AR_PRICE_TABLE_PATH` points at a JSON override file:

```json
{
  "gpt-4o-mini": { "input": 0.15, "output": 0.60, "embedding": 0.0 },
  "https://api.openai.com/v1|gpt-4o-mini": {
    "input": 0.15,
    "output": 0.60,
    "embedding": 0.0
  }
}
```

Prices are USD per million tokens. Provider-qualified keys
(`<base-url>|<model>`) override model-only keys when the same model name is
served by multiple providers.

By default, the bot also appends an `LLM usage and cost` footer to posted
reviews when token usage is available and the price table has matching entries
for the models used. Set `AR_REVIEW_COST_FOOTER=false` to keep recording
`per_review_cost_usd` without posting that footer.

The gateway shows a short finding ID and reply instructions on each inline
comment by default. Set `AR_FINDING_FEEDBACK_HINT=false` to hide this line.
The hidden finding marker remains available on both GitHub and Forgejo.
This version identifies findings but does not record the disposition of replies.

### 7.2.5 Tune signal-to-noise via `AR_SEVERITY_FLOOR`

Default is `warning`: every Note-severity finding is dropped
before posting. Notes function as the LLM's reasoning
scratchpad — externalising observations about the diff makes
the review pass more thorough — but they're pure noise on the
PR page once the verifier has finished (e.g. "💡 Note:
switching from `find()` to `match_indices()` ensures all
occurrences are checked"). The bot still generates the dropped
findings (so the metric counters and duration histogram aren't
distorted), but the floor runs **before the verifier**, so
cheap-tier LLM calls are saved on every dropped finding.

```
AR_SEVERITY_FLOOR=note     # opt back in to posting notes
AR_SEVERITY_FLOOR=warning  # default: drop notes, keep warnings + errors
AR_SEVERITY_FLOOR=error    # only post Error-severity findings
```

The bot validates the value at startup; an unrecognised
spelling falls through to the default (`warning`) with a warn
log so a typo doesn't silently invert the operator's signal-
to-noise expectation.

## 8. Learnings store

By default, learnings persist in the gateway's SQLite state path. Set
`AR_LEARNINGS_DB` to a file path to choose the location explicitly, or to
`:memory:` for volatile local evaluation.

**Backup:**
```bash
sqlite3 /var/lib/auto_review/learnings.db ".backup '/backup/learnings-$(date -I).db'"
```

**Inspect:**
```bash
auto-review learnings list   # every learning; uses AR_LEARNINGS_DB by default
auto-review learnings list --repo OWNER/REPO   # one repository's learnings
auto-review learnings list --unscoped          # legacy rows with no repository
auto-review learnings list --json | jq    # machine-readable
```

### Assign legacy learnings

Back up the store and inspect `auto-review learnings list` before assignment.
Opening an older SQLite store adds `repo` and `origin_pr`. It backfills the
repository for old review corrections starting with “Repository owner/repo
only.” DynamoDB infers that scope on read when the attribute is absent.
Check those assignments too, since a chat user could have typed the same
prefix. The table shows the original PR when known.

Reviews skip rows marked `repo=unscoped`, including malformed repository
names. The gateway logs their count at startup. AgentCore does not.
Assign only guidance that belongs in the destination repository.

```bash
auto-review learnings list --unscoped
auto-review learnings assign --id 12 --repo acme/web
auto-review learnings list --repo acme/web
```

Before using `--force` on DynamoDB, upgrade all AgentCore instances sharing
the table and let chat requests on older versions finish. An older instance
can complete a pending `forget` after reassignment and delete the moved row.

To correct an existing assignment, add `--force` to the single-ID command.
The text, embedding and origin PR stay unchanged. If every remaining unscoped
row belongs to one repository, migrate them together.

```bash
auto-review learnings assign --all-unscoped --repo acme/web
auto-review learnings list --unscoped
```

Bulk assignment skips scoped rows. Each update checks the current scope.
If an update fails, earlier assignments remain. Inspect the remaining rows
before retrying.

For AgentCore, use the same [CLI commands](./CLI.md#learnings) with the
DynamoDB table and your configured AWS region. Listing needs `Scan`, single
assignment needs `GetItem` and `UpdateItem`, and bulk needs all three.
Listing uses strongly consistent reads to show completed assignments.
Budget for the extra read capacity. A scan can still overlap a migration.
The current `agentcore serve` command configures only a reasoning model.
It skips learning retrieval because that requires an embedding model.
Assignment changes ownership in storage and does not enable retrieval.

```bash
unset AR_LEARNINGS_DB
table="$AGENTCORE_LEARNINGS_DYNAMODB_TABLE"
auto-review learnings list --learnings-dynamodb-table "$table" --unscoped
auto-review learnings assign --learnings-dynamodb-table "$table" --id 12 --repo acme/web
```

### Forget a single SQLite learning

```bash
auto-review learnings forget --id <ID>
```
This removes any learning, including unscoped ones and those of other
repositories, directly in the store, so operators can script bulk wipes without
going through a forge. `@<bot> forget` from a PR thread only removes learnings
of that PR's repository.

**Restore:** stop the gateway, replace the file, restart.

**Wipe everything:** delete the file, restart.

### 8.1 Symbol vector cache

The gateway stores cached symbol snippets and embeddings in `AR_VECTOR_DB`
using the key `(repo, path, name, line_start)`. Here `repo` is the lowercased
`owner/repo` of the PR being reviewed. Set `AR_VECTOR_DB=:memory:` for a cache
that lasts only until the gateway restarts.

On the first open of an older vector database, the gateway drops and
recreates the unscoped `vector_symbols` cache table in one transaction. It
logs `reset legacy vector cache to add repository scope` once when the reset
succeeds. The next review of each repository may take longer while it
re-embeds symbols. When downgrading to a version that predates repository
scoping, stop the gateway and set `AR_VECTOR_DB` to a new file path before
restarting. The older version creates an empty cache at that path. Keep the
original file so any learnings or review history stored there remain available.

---

## 9. Upgrade

Semver: 1.x minor releases should preserve documented configuration and CLI
contracts. Breaking operator-facing changes require a major release or an
explicit migration note. Always read the [CHANGELOG](../CHANGELOG.md) before
bumping.

```bash
# Build the new version with the pinned Nix toolchain
git -C /opt/auto_review pull
nix build /opt/auto_review -o /tmp/auto-review-result
sudo install -m 0755 /tmp/auto-review-result/bin/auto-review /usr/local/bin/auto-review

# Restart
sudo systemctl restart auto_review.service

# Smoke-test
curl -s http://localhost:8080/version | jq
auto-review ops doctor
```

The systemd unit ships under
`deploy/systemd/`; the install walkthrough lives in
[Deployment](./DEPLOYMENT.md#systemd-direct-host-service).

If the new version fails to start, restore the previous binary from your release
artifact or host backup. When restoring a version that predates repository
scoping, follow the [vector cache downgrade steps](#81-symbol-vector-cache)
before restarting. Restart the gateway and file an issue.

After upgrading **Forgejo** (not auto_review), restart auto_review too: it
keeps the Forgejo version it probed at first use for the life of the process,
so new review-thread capabilities (for example suggestion blocks on v18) are
picked up only after a restart.

### Migrating automatic approvals

The default is now `shadow`. **Deployments whose branch protection relies
on the bot's approval must set `approval.mode: on`** in the base branch's
`.auto_review.yaml`. Use nested keys as shown below.

```yaml
approval:
  mode: on
```

On both hosts, `on` approves only Ready reviews for merge readiness.
`shadow` reports eligibility and `off` disables automatic approvals.
Configure `critical_paths`, `allowed_authors`, `exclude_authors`,
`max_finding_severity`, `max_changed_files` and `max_changed_lines` as
described in the [user guide](./USER-GUIDE.md#merge-recommendation).
There is no operator ceiling or `AR_APPROVAL_MAX_MODE` environment variable.

Check dismissal permissions before rollout. If the host explicitly denies
dismissal of the bot's previous change request, `on` and `shadow` allow a
logged clearing approval. The host can count it as an approval despite its explanatory
text. Timeouts, rate limits and server errors leave the review as a comment.
The bot requires a complete HTTP 403 response with a recognized permission
message. An unfamiliar, missing or truncated response leaves the old block
for manual verification, as does a denied dismissal in `off`.

## 9.1 Forgejo review-comment resolution gap

Forgejo 15.0.0 does not provide a token-authenticated REST API for
resolving inline review conversations. Gitea documents
`POST /repos/{owner}/{repo}/pulls/comments/{id}/resolve`, but on
Forgejo that route currently returns `405 Method Not Allowed` with
`Allow: GET`. The working resolver is Forgejo's web form endpoint,
`/{owner}/{repo}/issues/resolve_conversation`, which is protected by
CSRF and requires a browser session cookie.

Automatic review-thread reconciliation requires Forgejo 18 or newer and
uses PAT-based API authentication. If the native API cannot establish which
of the bot's blocking threads are still open or confirm a resolution,
`auto_review` requests changes rather than approving. Updating a comment's
text or resolving it in the web UI is not a substitute for API confirmation.
On older instances, use the web UI for manual resolution and upgrade Forgejo
to enable automatic approval with thread verification.

---

## 10. Filing an issue

Before filing, capture:
- `GET /version` JSON
- `GET /info` JSON (runtime configuration: persistence backing,
  LLM tiers, poller status)
- `GET /metrics` snapshot
- `journalctl -u auto-review --since "1h ago" --no-pager > logs.txt`
- The exact commit-status `description` text from the failing PR
- Sanitised `.auto_review.yaml` (strip any sensitive `guidelines`
  text)
- Forgejo version (`GET /api/v1/version`)

Attach those to the issue. Do **not** include `AR_FORGEJO_TOKEN`,
`LLM_API_KEY`, or `WEBHOOK_SECRET` in any field.
