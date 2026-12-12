# ADR-0031: Finding identity and review state

## Status

Accepted

## Date

2026-12-11

## Context

Review history tracks the last successful SHA and cost per PR. Each push
replaces that row. To measure cost over time and tell whether a finding was
addressed, we need the individual reviews and the inline comments they posted.
People can edit comments and request another review of the same head.

## Decision

The findings store owns state. The hidden comment marker carries identity
only. Its anchor and text fingerprints support correlation across pushes.
The marker ID includes provider, repository, PR and head, but a forced rerun
of that head can repeat it. Pair it with the host review ID to distinguish
those postings and keep their feedback separate.

The gateway keeps a separate SQLite file. Each successful publication writes
one run keyed by provider, owner, repository, PR and review ID, plus its
inline findings, in one transaction. All tables include the provider. Counts
by severity include summary suggestions. Each entry in `ReviewOutcome.posted` starts
pending. GitHub can reject an inline anchor and accept a retry that folds
the findings and markers into the review body. These findings still count
as posted. Their comment IDs stay null because no inline thread exists.

A deterministic or model assessment can mark a finding addressed, not
addressed or unknown. Human feedback takes precedence and can mark it
addressed or dismiss it as incorrect or intentionally left unchanged.
Keep each actor's first reply per verb for that posting. Prefer author
replies, then the most recent reply, breaking timestamp ties by insertion
order. A later automated evaluation cannot change a human outcome.

For AgentCore, use a separate DynamoDB table partitioned by provider and
repository, with sort keys for PR, review, finding and feedback. The adapter
and AgentCore wiring are deferred.

## Consequences

Publication and incremental review history can succeed even if a findings
write fails. The gateway logs that failure and reports can have gaps. A
history purge also expires runs and cascades to findings and replies. The
files commit independently, so retry a partial purge. Operators must protect
both files and their backups as repository content.
