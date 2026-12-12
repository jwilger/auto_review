# GitHub repositories

The gateway service reviews GitHub pull requests through a **GitHub App**. It
can serve GitHub alone, or GitHub alongside Forgejo from the same process.
Review behavior, chat commands, repo config (`.auto_review.yaml`), learnings,
and review history are the same as on Forgejo; only the repository-host adapter
differs.

```text
GitHub App webhook ──> POST /webhooks/github ──> chat commands
                                              └─> optional CI gate ──> review
```

The gateway never uses a personal access token for GitHub. Each API call uses
an installation access token scoped to the single repository under review. The
gateway mints and caches these tokens from the App's private key.

## 1. Create the GitHub App

Create the App under your organization (**Settings → Developer settings →
GitHub Apps → New GitHub App**) or under your user account.

- **Webhook URL:** `https://<gateway-host>/webhooks/github`
- **Webhook secret:** a fresh random value (`openssl rand -hex 32`). This
  becomes `GITHUB_WEBHOOK_SECRET`.
- **Repository permissions:**

  | Permission | Access | Used for |
  |---|---|---|
  | Contents | Read & write | read for clone and `.auto_review.yaml`; write for resolving addressed bot-owned blocking threads |
  | Pull requests | Read & write | PR metadata, diffs, reviews, inline comments |
  | Issues | Read & write | PR conversation comments (chat replies) |
  | Checks | Read | read GitHub check runs when a repository enables CI gating |
  | Commit statuses | Read & write | read CI statuses and publish `auto_review` |
  | Metadata | Read | required by GitHub |

- **Subscribe to events:** *Pull request* for automatic review, plus
  *Issue comment* and *Pull request review comment* for chat commands.
  *Pull request* also delivers close and merge events for finding evaluation.
  Without it the gateway misses those events and automatic review triggers.
  Use [CLI backfill](./CLI.md#backfill-finding-outcomes) for missed closes.
  If you enable CI gating with an existing App, have installation owners
  accept the **Checks: Read** permission first.

After creating the App, note its **App ID** and generate a **private key**
(`.pem`). Install the App on the repositories it should review.

### Enable thread resolution on an existing App

If the App already has **Contents: Read & write** and the installation has
accepted that grant, no permissions change is needed. Upgrade auto_review to
use the grant for thread resolution; older versions used a **Contents: read**
token even when the App had write access.

If the grant is missing or has not been accepted:

1. As the App owner, open **Settings → Developer settings → GitHub Apps**,
   select **Edit** for the existing App, then open **Permissions & events**.
   Under **Repository permissions**, set **Contents** to **Read & write**
   and save. Keep **Pull requests** at **Read & write**.
2. Have an owner of each account or organization where the App is installed
   review and accept the updated permissions. Changing the App registration
   alone does not give existing installations the new access. See
   [GitHub's guide to modifying an App's permissions][app-permissions].

[GitHub treats resolving a review thread as a merge-level operation][resolve-permission].
The App-level grant is broader than thread resolution: **Contents: write** can
also modify repository contents. Limit the installation to repositories you
intend to grant that access to. auto_review still requests **Contents: read**
for normal review and uses a separate, single-repository **Contents: write**
token only for the native `resolveReviewThread` mutation. Inventory and
verification after resolution still use the normal token.

If a review says it could not confirm thread resolution, check the service logs
for `could not confirm bot thread resolution`. If the token request was denied
or `ResolveThread` returned `FORBIDDEN`, verify the installation accepted the
permissions above before asking for another review. The logs distinguish those
failures from `could not inventory bot review threads` and `could not recheck
bot review threads before approval`. auto_review does not approve while
resolution remains unverified.

[app-permissions]: https://docs.github.com/en/apps/maintaining-github-apps/modifying-a-github-app-registration#changing-the-permissions-of-a-github-app
[resolve-permission]: https://github.com/github/gh-aw/issues/35726

The bot's GitHub login is `<app-slug>[bot]`. Users mention it as
`@<app-slug>`. Name the App `auto-review` to keep the familiar
`@auto-review` handle.

## 2. Configure the gateway

Add the App credentials to the gateway environment, for example
`/etc/auto_review/auto_review.env`:

```sh
GITHUB_APP_ID=123456
GITHUB_APP_PRIVATE_KEY="-----BEGIN RSA PRIVATE KEY-----\n...\n-----END RSA PRIVATE KEY-----"
GITHUB_WEBHOOK_SECRET=<webhook secret from step 1>
LLM_BASE_URL=https://api.openai.com
LLM_API_KEY=<provider key>
LLM_REASONING_MODEL=gpt-4o-mini
# For OpenAI reasoning models (gpt-5.x, gpt-6.x, o-series) also set:
# LLM_OMIT_TEMPERATURE=true
```

| Variable | Required | Notes |
|---|---|---|
| `GITHUB_APP_ID` | yes | Numeric App ID. Setting any of the first three variables enables GitHub and requires all three. |
| `GITHUB_APP_PRIVATE_KEY` | yes | PEM private key. Literal `\n` escapes are converted to newlines. |
| `GITHUB_WEBHOOK_SECRET` | yes | Verifies `X-Hub-Signature-256`. Keep it distinct from Forgejo's `WEBHOOK_SECRET`. |
| `GITHUB_API_URL` | no | Defaults to `https://api.github.com`. For GitHub Enterprise Server use `https://<host>/api/v3`. |
| `GITHUB_BOT_LOGIN` | no | Defaults to `<app-slug>[bot]` from `GET /app`. Used to ignore the bot's own comments and find its prior reviews. |
| `GITHUB_BOT_NAME` | no | Defaults to `<app-slug>`. The `@<handle>` users mention. |

`FORGEJO_BASE_URL`, `AR_FORGEJO_TOKEN`, and `WEBHOOK_SECRET` become optional
once a GitHub App is configured. In a GitHub-only gateway,
`/webhooks/forgejo` answers `404` and the Forgejo chat poller does not run.

At startup the gateway authenticates as the App (`GET /app`) and refuses to
start if the App ID, private key, or API URL is wrong. Setting both
`GITHUB_BOT_LOGIN` and `GITHUB_BOT_NAME` skips that call.

Helm: set `config.githubAppId` (and optionally `config.githubApiUrl`,
`config.githubBotLogin`, `config.githubBotName`) plus
`secrets.githubAppPrivateKey` and `secrets.githubWebhookSecret`, or provide
them in `secrets.secretRef`. `config.forgejoBaseUrl` may then be left empty.

## 3. Verify

```sh
curl -fsS https://<gateway-host>/info | jq '.providers'   # ["github"] or ["forgejo","github"]
curl -fsS https://<gateway-host>/readyz                   # "github reachable (app <slug>)"
```

In the App settings, **Advanced → Recent Deliveries** should show the initial
`ping` delivery answered with `200`.

## 4. Verify automatic review

Open a non-draft PR. By default, the App queues a review without waiting for
CI. It also reacts to new commits, reopened PRs, PRs marked ready for review,
title or description edits, top-level PR comments, and inline replies. Edits
and comments can trigger review at an unchanged SHA, subject to the same
admission policy. Bot comments do not trigger another review. Comments addressed
to the bot continue through the chat command path. No review-specific workflow
or repository secret is needed, including for fork PRs.

To review drafts or wait for particular CI jobs, add either option to
`.auto_review.yaml` on the PR's **base branch**:

```yaml
automatic_review:
  allow_drafts: true
  required_checks:
    Test: pass
    Coverage: complete
```

`allow_drafts` defaults to `false`, and `required_checks` defaults to empty.
Existing `github_automatic_review` sections still work when the shared
`automatic_review` section is absent; if both are present, the shared section
wins (the two sections are not merged).
Use exact check-run names or commit status contexts. Every listed name must
appear on the current PR head or GitHub test merge commit, and every matching
result must satisfy its requirement. `pass` accepts success, skipped, or
neutral; `complete` also accepts terminal failures. Missing names and
unreadable results block a configured wait. Unlisted results and the
`auto_review` context do not count. Checks reported only on the base branch
(for example, some `pull_request_target` workflows) cannot satisfy this gate.

For a configured wait, the gateway posts `auto_review waiting for CI` unless
a review status already exists for that commit (a canceled or timed-out wait
can be replaced). It allows 30 seconds for CI to register, then polls with
backoff for up to two hours and rechecks when a worker becomes available.
If the watch expires or the PR is no longer eligible, the gateway attempts
to replace its pending status with an error, but only if its status is still
latest. A restart or a lost response can leave a pending status visible.
The gateway starts each watch with the policy from the base branch and
rechecks it when a worker becomes available. If the policy changed, it
discards the queued review rather than using the old rules. An unreadable or
invalid config does not fall back to immediate automatic review. A maintainer
can request `@auto-review re-review` without this automatic admission policy.

Remove existing review-request steps after confirming App delivery. The
bundled action is now a no-op. Older pinned versions may still call
`/reviews/ci`; valid authenticated GitHub requests are accepted without
starting a review. Keep `AR_CI_REVIEW_TOKEN` and the corresponding workflow
secret while those pinned callers remain, or if Forgejo CI uses the endpoint.

## Chat commands

Mention the bot in a PR conversation comment or in an inline review comment:

```text
@auto-review help
@auto-review re-review
@auto-review remember Prefer thiserror for library error types
```

GitHub delivers inline review-comment webhooks reliably, so the GitHub path
needs no poller. Comments from bot accounts, including the App itself, are
ignored to prevent reply loops. Edited and deleted comments never re-run a
command.

## GitHub-specific behavior

- **Inline comments** anchor to file line numbers on the new side of the diff.
  GitHub rejects a whole review if any inline comment falls outside the diff.
  When that happens, the gateway reposts the review with those comments folded
  into the review body, so no finding is lost.
- **Commit status** uses the `auto_review` context. Descriptions are trimmed
  to GitHub's 140-character limit. Require the check in branch protection to
  gate merges on the review.
- **Review state** values from GitHub (`CHANGES_REQUESTED`, `COMMENTED`) are
  normalized, so override and outstanding-finding logic behaves the same as
  on Forgejo.
- **Clone URLs** come from the repository's `clone_url`, so GitHub.com,
  GitHub Enterprise Server, and GHE.com data-residency hosts all work.

## Running Forgejo and GitHub together

Both providers share the learnings store, review history, vector store,
and metrics. Each provider has its own review
dispatcher, so `AR_REVIEW_CONCURRENCY` caps in-flight reviews per provider.
Review history is keyed by owner, repository, and PR number. Avoid serving an
identically named repository from both forges on one gateway; incremental
review would compare against the other forge's last-reviewed SHA.
