# ADR-0030: Opt in to automatic approval

## Status

Accepted

## Date

2026-12-11

## Context

A review without Error findings used to approve even changes to sensitive
paths. Repository owners need to observe which reviews qualify before
allowing the bot to satisfy branch protection. A comment alone leaves a
previous change request in effect.

## Decision

Use the base branch's `approval.mode` on both hosts. There is no operator
ceiling. Default to `shadow` and explain what the bot would do. Only `on`
approves for merge readiness, and only on a deterministic Ready result.
All modes request changes for blocking reviews.

Before posting a non-blocking comment, dismiss the bot's own stale change
request after rechecking its identity. If the host denies dismissal, log it
and submit an approval explicitly labeled as clearing only that request.
Never approve automatically in `off`, for the bot's own PRs, or with
unknown identities or an invalid policy. A lookup failure, rate limit, server
error or lost response cannot authorize a clearing approval.

## Consequences

Repositories relying on bot approval must opt in. A host can count a
clearing approval toward branch protection even in shadow mode. In off
mode a refused dismissal may require manual cleanup. Repository admins
retain control over merge requirements and chat approval permissions.
