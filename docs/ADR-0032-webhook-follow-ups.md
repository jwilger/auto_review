# ADR-0032: Low-cost follow-up work from pull request webhooks

## Status

Accepted

## Date

2026-12-12

## Context

ADR-0012 gates semantic review on CI. A closed pull request may never
receive another CI event, and a squash merge creates a commit that differs
from the head the author submitted. To measure what happened to findings
recorded under ADR-0031, the gateway needs the final submitted revision.

## Decision

Signed pull request webhooks may start low-cost follow-up work independently
of review admission. On close, acknowledge the delivery and evaluate retained
findings in the background using the base repository, provider, PR number
and head SHA. Record whether the host reports a merge. Use the existing
bounded Cheap-tier judge and preserve human feedback.

Future metadata checks on edits may follow this pattern. Any edit that
requests semantic review still goes through normal eligibility and CI
checks. This decision leaves review dispatch and approval policy unchanged.

## Consequences

Close events never post a review. Operators can disable automatic evaluation
with `AR_OUTCOME_EVALUATION=0`. A successful webhook acknowledgement does
not guarantee completion. Missing subscriptions, downtime or interrupted
work can leave gaps. Operators can backfill one PR from the CLI using the
same store and judge.
