//! Bot-owned blocking review threads through both GitHub review hosts.

use ar_forge::{DiffSide, OwnedReviewThread, ReviewHost, ReviewThreadAnchor, ReviewThreadRevision};
use ar_github::{AppReviewHost, Client, GitHubAppJwt, InstallationReviewHost};
use core::error::Error;
use core::slice::from_ref;
use serde_json::{json, Value};
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const TOKEN: &str = "Bearer installation-token";
const BLOCKER: &str = "\u{1f534} **Error:** (blocking) Problem";
const KEY_BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
const KEY_END: &str = "-----END PRIVATE KEY-----";

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

#[expect(
    clippy::default_numeric_fallback,
    reason = "integer fields are mock JSON wire values"
)]
async fn identity(server: &MockServer, app_auth: impl wiremock::Match + 'static) {
    Mock::given(method("GET"))
        .and(path("/app"))
        .and(app_auth)
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"id": 12345, "slug": "trusted"})),
        )
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/users/trusted%5Bbot%5D"))
        .and(header("authorization", TOKEN))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": 77, "login": "trusted[bot]", "type": "Bot"})),
        )
        .mount(server)
        .await;
}

async fn graphql(
    server: &MockServer,
    operation: &'static str,
    variables: Value,
    response: Value,
    count: u64,
) {
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(header("authorization", TOKEN))
        .and(move |req: &Request| {
            req.body_json::<Value>().is_ok_and(|body| {
                body.get("operationName").and_then(Value::as_str)
                    == operation.split_once(' ').map(|(_, name)| name)
                    && body
                        .get("query")
                        .and_then(Value::as_str)
                        .is_some_and(|query| query.contains(operation))
                    && body.get("variables") == Some(&variables)
            })
        })
        .respond_with(ResponseTemplate::new(200).set_body_json(response))
        .expect(count)
        .mount(server)
        .await;
}

fn comment(id: &str, kind: &str, account: u64, body: &str, parent: Option<&str>) -> Value {
    json!({"id": id, "body": body, "author": {"__typename": kind, "databaseId": account},
        "replyTo": parent.map(|parent_id| json!({"id": parent_id}))})
}

fn connection(nodes: Vec<Value>, count: usize, next: Option<&str>) -> Value {
    json!({"nodes": Value::Array(nodes), "totalCount": count,
        "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next}})
}

fn thread(id: &str, resolved: bool, comments: &Value) -> Value {
    json!({"id": id, "isResolved": resolved, "path": "src/lib.rs", "comments": comments})
}

fn at_current_line(mut thread: Value, side: &str) -> Value {
    const LINE: u32 = 8;
    if let Some(row) = thread.as_object_mut() {
        row.extend([
            ("diffSide".to_owned(), json!(side)),
            ("isOutdated".to_owned(), json!(false)),
            ("line".to_owned(), json!(LINE)),
        ]);
    }
    thread
}

fn threads(nodes: Vec<Value>, count: usize, next: Option<&str>) -> Value {
    json!({"data": {"repository": {"pullRequest": {
        "headRefOid": "head", "baseRefOid": "base", "state": "OPEN",
        "reviewThreads": connection(nodes, count, next)
    }}}})
}

#[expect(
    clippy::default_numeric_fallback,
    reason = "PR number is a mock JSON wire value"
)]
async fn inventory(server: &MockServer, after: Option<&str>, response: Value, count: u64) {
    graphql(
        server,
        "query ReviewThreads",
        json!({"owner": "o", "repo": "r", "number": 5, "after": after}),
        response,
        count,
    )
    .await;
}

fn installation_host(server: &MockServer) -> TestResult<InstallationReviewHost> {
    Ok(
        InstallationReviewHost::new(Client::new(&server.uri(), "app-jwt")?, "installation-token")
            .with_bot_login("wrong[bot]"),
    )
}

#[expect(
    clippy::default_numeric_fallback,
    reason = "installation ID is a mock JSON wire value"
)]
async fn app_host(server: &MockServer) -> TestResult<AppReviewHost> {
    Mock::given(method("GET"))
        .and(path("/repos/o/r/installation"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 42})))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/app/installations/42/access_tokens"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "token": "installation-token", "expires_at": "2099-01-01T00:00:00Z"
        })))
        .mount(server)
        .await;
    let (_, after_begin) = include_str!("app_jwt.rs")
        .split_once(KEY_BEGIN)
        .ok_or("key start")?;
    let (key, _) = after_begin.split_once(KEY_END).ok_or("key end")?;
    let signer =
        GitHubAppJwt::from_rsa_pem(12345, format!("{KEY_BEGIN}{key}{KEY_END}").as_bytes())?;
    Ok(
        AppReviewHost::new(Client::with_app_signer(&server.uri(), signer)?)
            .with_bot_login("wrong[bot]"),
    )
}

async fn review_host(server: &MockServer, per_repository: bool) -> TestResult<Box<dyn ReviewHost>> {
    if per_repository {
        identity(server, |req: &Request| {
            req.headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.starts_with("Bearer ey"))
        })
        .await;
        Ok(Box::new(app_host(server).await?))
    } else {
        identity(server, header("authorization", "Bearer app-jwt")).await;
        Ok(Box::new(installation_host(server)?))
    }
}

#[expect(
    clippy::panic_in_result_fn,
    clippy::tests_outside_test_module,
    reason = "integration tests use assertions for detailed failures and Result for setup"
)]
#[tokio::test]
async fn both_hosts_inventory_and_resolve_only_the_owned_blocking_root() -> TestResult {
    for per_repository in [false, true] {
        let server = MockServer::start().await;
        let host = review_host(&server, per_repository).await?;
        let human = thread(
            "human",
            false,
            &connection(
                vec![comment("h", "User", 88, BLOCKER, None)],
                2,
                Some("human-reply"),
            ),
        );
        graphql(
            &server,
            "query ThreadComments",
            json!({"id": "human", "after": "human-reply"}),
            json!({"data": {"node": thread("human", false, &connection(vec![comment("b", "Bot", 77, BLOCKER, Some("h"))], 2, None))}}),
            0,
        )
        .await;
        let other_bot = thread(
            "other-bot",
            false,
            &connection(vec![comment("other", "Bot", 12345, BLOCKER, None)], 1, None),
        );
        let advisory = thread(
            "advisory",
            false,
            &connection(
                vec![comment("note", "Bot", 77, "Just a note", None)],
                1,
                None,
            ),
        );
        let resolved = thread(
            "resolved",
            true,
            &connection(vec![comment("old", "Bot", 77, BLOCKER, None)], 1, None),
        );
        inventory(
            &server,
            None,
            threads(vec![human, other_bot, advisory, resolved], 5, Some("later")),
            2,
        )
        .await;
        let owned_root = thread(
            "owned",
            false,
            &connection(
                vec![comment("root", "Bot", 77, BLOCKER, None)],
                2,
                Some("reply"),
            ),
        );
        let side = if per_repository { "LEFT" } else { "RIGHT" };
        let anchored_root = at_current_line(owned_root, side);
        inventory(
            &server,
            Some("later"),
            threads(vec![anchored_root], 5, None),
            2,
        )
        .await;
        graphql(&server, "query ThreadComments", json!({"id": "owned", "after": "reply"}),
            json!({"data": {"node": thread("owned", false, &connection(vec![comment("reply", "User", 88, "Fixed the condition", Some("root"))], 2, None))}}), 2).await;
        graphql(&server, "mutation ResolveThread", json!({"id": "owned"}),
            json!({"data": {"resolveReviewThread": {"thread": {"id": "owned", "isResolved": true}}}}), 1).await;

        let owned = host.unresolved_owned_review_threads("o", "r", 5).await?;
        let mut expected = OwnedReviewThread::new(
            "owned".into(),
            "src/lib.rs".into(),
            BLOCKER.into(),
            vec!["Fixed the condition".into()],
        );
        expected.anchor = Some(if per_repository {
            ReviewThreadAnchor::old_side("head".to_owned(), "base".to_owned(), 8)
        } else {
            ReviewThreadAnchor::new_side("head".to_owned(), 8)
        });
        expected.revision = Some(ReviewThreadRevision::new("base".into(), "head".into()));
        assert_eq!(owned, from_ref(&expected));
        host.resolve_owned_review_thread("o", "r", 5, &expected)
            .await?;
        server.verify().await;
    }
    Ok(())
}

#[expect(
    clippy::panic_in_result_fn,
    clippy::tests_outside_test_module,
    reason = "integration tests use assertions for detailed failures and Result for setup"
)]
#[tokio::test]
async fn inventory_keeps_original_root_coordinates_separate_from_current_dedup() -> TestResult {
    const ORIGINAL: &str = "1234567890abcdef1234567890abcdef12345678";
    const ORIGINAL_LINE: u32 = 21;
    const BOT_ID: u64 = 77;

    let server = MockServer::start().await;
    identity(&server, header("authorization", "Bearer app-jwt")).await;
    let historical_comment = |id: &str, parent: Option<&str>, line: Option<u32>, file: &str| {
        json!({"id": id, "body": BLOCKER, "author": {"__typename": "Bot", "databaseId": BOT_ID},
            "replyTo": parent.map(|parent_id| json!({"id": parent_id})),
            "originalCommit": {"oid": ORIGINAL}, "originalLine": line, "path": file})
    };
    let root = historical_comment("root", None, Some(ORIGINAL_LINE), "src/lib.rs");
    let comments = connection(vec![root], 1, None);
    let mut outdated = at_current_line(thread("outdated", false, &comments), "RIGHT");
    outdated
        .as_object_mut()
        .ok_or("outdated thread fixture")?
        .extend([
            ("isOutdated".to_owned(), json!(true)),
            ("line".to_owned(), Value::Null),
        ]);

    let reply = historical_comment("reply", Some("root"), Some(ORIGINAL_LINE), "src/lib.rs");
    let missing = connection(
        vec![historical_comment("root", None, None, "src/lib.rs")],
        2,
        Some("next"),
    );
    graphql(
        &server,
        "query ThreadComments",
        json!({"id": "missing", "after": "next"}),
        json!({"data": {"node": thread("missing", false, &connection(vec![reply], 2, None))}}),
        1,
    )
    .await;
    let mismatched = connection(
        vec![historical_comment(
            "root",
            None,
            Some(ORIGINAL_LINE),
            "src/renamed.rs",
        )],
        1,
        None,
    );
    inventory(
        &server,
        None,
        threads(
            vec![
                outdated,
                at_current_line(thread("current", false, &comments), "RIGHT"),
                at_current_line(thread("left", false, &comments), "LEFT"),
                at_current_line(thread("missing", false, &missing), "RIGHT"),
                at_current_line(thread("mismatched", false, &mismatched), "RIGHT"),
            ],
            5,
            None,
        ),
        1,
    )
    .await;

    let owned = installation_host(&server)?
        .unresolved_owned_review_threads("o", "r", 5)
        .await?;
    let current = ReviewThreadAnchor::new_side("head".to_owned(), 8);
    let left = ReviewThreadAnchor::old_side("head".into(), "base".into(), 8);
    let historical = ReviewThreadAnchor::new_side(ORIGINAL.to_owned(), ORIGINAL_LINE);
    assert_eq!(
        owned
            .iter()
            .map(|thread| (
                thread.id.as_str(),
                thread.anchor.as_ref(),
                thread.historical_anchor.as_ref()
            ))
            .collect::<Vec<_>>(),
        [
            ("outdated", None, Some(&historical)),
            ("current", Some(&current), Some(&historical)),
            ("left", Some(&left), None),
            ("missing", Some(&current), None),
            ("mismatched", Some(&current), None),
        ]
    );
    let requests = server.received_requests().await.ok_or("request log")?;
    let body = requests
        .iter()
        .filter_map(|request| request.body_json::<Value>().ok())
        .find(|body| body.get("operationName").and_then(Value::as_str) == Some("ReviewThreads"))
        .ok_or("inventory GraphQL request")?;
    let query = body
        .get("query")
        .and_then(Value::as_str)
        .ok_or("inventory query text")?;
    assert!(query.contains("originalCommit { oid } originalLine path"));
    Ok(())
}

#[expect(
    clippy::panic_in_result_fn,
    clippy::tests_outside_test_module,
    reason = "integration tests use assertions for detailed failures and Result for setup"
)]
#[tokio::test]
async fn partial_graphql_data_cannot_be_a_complete_inventory() -> TestResult {
    let server = MockServer::start().await;
    identity(&server, header("authorization", "Bearer app-jwt")).await;
    let mut partial = threads(vec![], 0, None);
    partial
        .as_object_mut()
        .ok_or("invalid stub response")?
        .insert("errors".into(), json!([{"message": "Permission denied"}]));
    inventory(&server, None, partial, 1).await;
    let error = installation_host(&server)?
        .unresolved_owned_review_threads("o", "r", 5)
        .await
        .err()
        .ok_or("partial data must not be accepted")?;
    assert!(error.message().contains("GraphQL"), "{error}");
    Ok(())
}

#[expect(
    clippy::panic_in_result_fn,
    clippy::tests_outside_test_module,
    reason = "integration tests use assertions for detailed failures and Result for setup"
)]
#[tokio::test]
async fn pagination_cannot_finish_with_missing_replies_or_a_stalled_cursor() -> TestResult {
    for missing_replies in [false, true] {
        let server = MockServer::start().await;
        identity(&server, header("authorization", "Bearer app-jwt")).await;
        let comments = connection(
            vec![comment("root", "Bot", 77, BLOCKER, None)],
            2,
            Some("reply"),
        );
        if missing_replies {
            let root = thread("owned", false, &comments);
            inventory(&server, None, threads(vec![root], 1, None), 1).await;
            graphql(
                &server,
                "query ThreadComments",
                json!({"id": "owned", "after": "reply"}),
                json!({"data": {"node": thread("owned", false, &connection(vec![], 2, None))}}),
                1,
            )
            .await;
        } else {
            let resolved = thread("already-resolved", true, &connection(vec![], 0, None));
            inventory(
                &server,
                None,
                threads(vec![resolved], 3, Some("stalled")),
                1,
            )
            .await;
            let also_resolved = thread("also-resolved", true, &connection(vec![], 0, None));
            inventory(
                &server,
                Some("stalled"),
                threads(vec![also_resolved], 3, Some("stalled")),
                1,
            )
            .await;
        }
        let error = installation_host(&server)?
            .unresolved_owned_review_threads("o", "r", 5)
            .await
            .err()
            .ok_or("incomplete pagination must not produce a snapshot")?;
        let reason = if missing_replies {
            "nodes do not match its total"
        } else {
            "repeated pagination cursor"
        };
        assert!(error.message().contains(reason), "{error}");
        server.verify().await;
    }
    Ok(())
}

#[expect(
    clippy::panic_in_result_fn,
    clippy::tests_outside_test_module,
    reason = "integration tests use assertions for detailed failures and Result for setup"
)]
#[tokio::test]
async fn denied_resolution_preserves_permission_diagnostic_with_null_payload() -> TestResult {
    let server = MockServer::start().await;
    identity(&server, header("authorization", "Bearer app-jwt")).await;
    let root = thread(
        "target",
        false,
        &connection(vec![comment("root", "Bot", 77, BLOCKER, None)], 1, None),
    );
    inventory(&server, None, threads(vec![root], 1, None), 2).await;
    graphql(
        &server,
        "mutation ResolveThread",
        json!({"id": "target"}),
        json!({"data": {"resolveReviewThread": null}, "errors": [
            {"type": "FORBIDDEN", "message": "Resource not accessible by integration"},
            {"message": "arbitrary server text must not be logged"}
        ]}),
        1,
    )
    .await;
    let host = installation_host(&server)?;
    let owned = host.unresolved_owned_review_threads("o", "r", 5).await?;
    let target = owned.first().ok_or("expected the owned blocker")?;
    let error = host
        .resolve_owned_review_thread("o", "r", 5, target)
        .await
        .err()
        .ok_or("GitHub denial must not confirm resolution")?;
    assert!(error.message().contains("ResolveThread"), "{error}");
    assert!(error.message().contains("FORBIDDEN"), "{error}");
    assert!(error.message().contains("Contents: write"), "{error}");
    assert!(
        !error.message().contains("arbitrary server text"),
        "{error}"
    );
    server.verify().await;
    Ok(())
}

#[expect(
    clippy::panic_in_result_fn,
    clippy::tests_outside_test_module,
    reason = "integration tests use assertions for detailed failures and Result for setup"
)]
#[tokio::test]
async fn resolve_refuses_unowned_roots_and_requires_positive_confirmation() -> TestResult {
    for still_owned in [false, true] {
        let server = MockServer::start().await;
        identity(&server, header("authorization", "Bearer app-jwt")).await;
        let root_kind = if still_owned { "Bot" } else { "User" };
        let root = thread(
            "target",
            false,
            &connection(vec![comment("root", root_kind, 77, BLOCKER, None)], 1, None),
        );
        inventory(&server, None, threads(vec![root], 1, None), 1).await;
        graphql(&server, "mutation ResolveThread", json!({"id": "target"}),
            json!({"data": {"resolveReviewThread": {"thread": {"id": "target", "isResolved": false}}}}), u64::from(still_owned)).await;
        let mut asserted =
            OwnedReviewThread::new("target".into(), "src/lib.rs".into(), BLOCKER.into(), vec![]);
        asserted.revision = Some(ReviewThreadRevision::new("base".into(), "head".into()));
        assert!(installation_host(&server)?
            .resolve_owned_review_thread("o", "r", 5, &asserted)
            .await
            .is_err());
        server.verify().await;
    }
    Ok(())
}

#[expect(
    clippy::default_numeric_fallback,
    clippy::panic_in_result_fn,
    clippy::tests_outside_test_module,
    reason = "integration assertions use JSON wire numbers and Result for setup"
)]
#[tokio::test]
async fn both_hosts_list_inline_review_comments_across_pages() -> TestResult {
    for per_repository in [false, true] {
        let server = MockServer::start().await;
        let host = review_host(&server, per_repository).await?;
        let first: Vec<_> = (1..=100)
            .map(|id| {
                json!({"id": id, "body": "finding", "path": "lib.rs", "line": 12,
                    "side":"RIGHT", "start_line": 9, "user": {"login": "bot"}, "pull_request_review_id": 7})
            })
            .collect();
        let second = vec![
            json!({"id": 101, "body": "reply", "path": "lib.rs", "line": 9, "side":"LEFT",
                "start_line": null, "user": {"login": "human"}, "in_reply_to_id": 1,
                "pull_request_review_id": 8}),
            json!({"id": 102, "body": "outdated", "path": "old.rs", "line": null,
                "start_line": null, "original_line": 2, "user": null}),
        ];
        for (page, rows) in [("1", first), ("2", second)] {
            Mock::given(method("GET"))
                .and(path("/repos/o/r/pulls/5/comments"))
                .and(header("authorization", TOKEN))
                .and(query_param("per_page", "100"))
                .and(query_param("page", page))
                .respond_with(ResponseTemplate::new(200).set_body_json(rows))
                .expect(1)
                .mount(&server)
                .await;
        }

        let rows = host.list_inline_review_comments("o", "r", 5).await?;
        assert_eq!(rows.len(), 102);
        let root = rows.first().ok_or("missing root")?;
        assert_eq!(root.id, 1);
        assert_eq!(root.body, "finding");
        assert_eq!(root.author, "bot");
        assert_eq!(root.path, "lib.rs");
        assert_eq!((root.line, root.line_end), (Some(9), Some(12)));
        assert_eq!(root.review_id, Some(7));
        assert_eq!(root.in_reply_to, None);
        assert_eq!(root.resolved, None);
        let reply = rows.get(100).ok_or("missing reply")?;
        assert_eq!((reply.line, reply.line_end), (root.line, None));
        assert_eq!(root.side, Some(DiffSide::New));
        assert_eq!(reply.side, Some(DiffSide::Old));
        assert_eq!(reply.in_reply_to, Some(1));
        assert_eq!(reply.author, "human");
        let outdated = rows.last().ok_or("missing outdated")?;
        assert_eq!((outdated.line, outdated.line_end), (None, None));
        assert_eq!(outdated.author, "");
        assert_eq!(outdated.side, None);
    }
    Ok(())
}

#[expect(
    clippy::panic_in_result_fn,
    clippy::tests_outside_test_module,
    reason = "integration assertions use Result for setup"
)]
#[tokio::test]
async fn inline_review_comments_distinguish_full_and_capped_last_page() -> TestResult {
    const PAGES: u32 = 30;
    const ROWS: u32 = 100;
    for capped in [true, false] {
        let server = MockServer::start().await;
        let host = installation_host(&server)?;
        for page in 1..=PAGES {
            let rows: Vec<_> = (0..ROWS)
                .map(|id| json!({"id": (page - 1) * ROWS + id + 1, "body":"ok", "path":"a"}))
                .collect();
            let link = if page < PAGES || capped {
                format!(
                    r#"<https://api.github.com/comments?page={}>; rel="next""#,
                    page + 1
                )
            } else {
                r#"<https://api.github.com/comments?page=29>; rel="prev""#.to_owned()
            };
            Mock::given(method("GET"))
                .and(path("/repos/o/r/pulls/5/comments"))
                .and(query_param("page", page.to_string()))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("link", link)
                        .set_body_json(rows),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        let result = host.list_inline_review_comments("o", "r", 5).await;
        if capped {
            assert!(result.is_err());
        } else {
            assert_eq!(result?.len(), 3000);
        }
    }
    Ok(())
}
