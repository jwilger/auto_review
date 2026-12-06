//! Exercise the dispatcher with native review publication, inventory and resolution.

#![expect(
    clippy::default_numeric_fallback,
    reason = "fixture integers represent identical JSON numbers regardless of Rust's default integer type"
)]

use super::{
    job_at, pr_repo_with_pushes, router_with, run_review_job, CannedProvider,
    InMemoryReviewHistory, RecordingReviewHost, ReviewHost,
};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};
use serde_json::{json, Value};
use wiremock::matchers::{body_json, body_partial_json, header, method, path, query_param};
use wiremock::{
    Match as _, Mock, MockBuilder, MockServer, Request, Respond as _, ResponseTemplate,
};

const FORGEJO_REVIEWS: &str = "/api/v1/repos/alice/widgets/pulls/42/reviews";
const FORGEJO_COMMENTS: &str = "/api/v1/repos/alice/widgets/pulls/42/reviews/1/comments";
const FORGEJO_RESOLVE: &str = "/api/v1/repos/alice/widgets/pulls/comments/10/resolve";
const GITHUB_REVIEWS: &str = "/repos/alice/widgets/pulls/42/reviews";
const GITHUB_TOKEN: &str = "Bearer installation-token";
const GITHUB_RESOLVE_TOKEN: &str = "Bearer resolve-token";
const GITHUB_INSTALLATION_TOKENS: &str = "/app/installations/12345/access_tokens";
const CAPACITY: &str = "src/capacity.rs";

#[derive(Clone, Copy)]
enum Forge {
    Forgejo,
    GitHub(GitHubResolution),
}

#[derive(Clone, Copy)]
enum GitHubResolution {
    Denied,
    Granted,
    ReadbackFailed,
    SnapshotChanged,
    TokenDenied,
}

impl Forge {
    const fn follow_up_verdict(self) -> &'static str {
        match self {
            Self::Forgejo => "APPROVED",
            Self::GitHub(GitHubResolution::Granted) => "APPROVE",
            Self::GitHub(
                GitHubResolution::Denied
                | GitHubResolution::ReadbackFailed
                | GitHubResolution::SnapshotChanged
                | GitHubResolution::TokenDenied,
            ) => "REQUEST_CHANGES",
        }
    }

    async fn host(self, server: &MockServer) -> Box<dyn ReviewHost> {
        match self {
            Self::Forgejo => {
                get(server, "/api/v1/version", json!({"version": "18.0.0"})).await;
                get(server, "/api/v1/user", json!({"id": 42})).await;
                Box::new(ar_forgejo::Client::new(&server.uri(), "token").unwrap())
            }
            Self::GitHub(outcome) => {
                mock_github_installation_tokens(server, outcome).await;
                Mock::given(method("GET"))
                    .and(path("/app"))
                    .and(header("authorization", "Bearer app-jwt"))
                    .respond_with(ok(json!({"id": 12345, "slug": "trusted"})))
                    .mount(server)
                    .await;
                Mock::given(method("GET"))
                    .and(path("/users/trusted%5Bbot%5D"))
                    .and(header("authorization", GITHUB_TOKEN))
                    .respond_with(ok(
                        json!({"id": 77, "login": "trusted[bot]", "type": "Bot"}),
                    ))
                    .mount(server)
                    .await;
                let host = ar_github::AppReviewHost::new(
                    ar_github::Client::new(&server.uri(), "app-jwt").unwrap(),
                );
                host.remember_installation("alice", "widgets", 12345).await;
                Box::new(host)
            }
        }
    }

    async fn mount_original_inventory(
        self,
        server: &MockServer,
        posted: &Value,
        head: &str,
        base: &str,
    ) {
        let resolved = Arc::new(AtomicBool::new(false));
        let comment = &posted["comments"][0];
        match self {
            Self::Forgejo => mount_forgejo_thread(server, posted, comment, resolved).await,
            Self::GitHub(outcome) => {
                mount_github_thread(server, posted, comment, head, base, resolved, outcome).await;
            }
        }
    }

    const fn reviews_path(self) -> &'static str {
        match self {
            Self::Forgejo => FORGEJO_REVIEWS,
            Self::GitHub(_) => GITHUB_REVIEWS,
        }
    }
}

fn ok(body: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

fn forgejo_inventory() -> MockBuilder {
    Mock::given(method("GET"))
        .and(path(FORGEJO_REVIEWS))
        .and(query_param("page", "1"))
        .and(query_param("limit", "50"))
}

async fn mock_github_installation_tokens(server: &MockServer, outcome: GitHubResolution) {
    Mock::given(method("GET"))
        .and(path("/repos/alice/widgets/installation"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(server)
        .await;
    for (permissions, token) in [
        (
            json!({"contents": "read", "issues": "write", "pull_requests": "write", "statuses": "write"}),
            "installation-token",
        ),
        (
            json!({"contents": "write", "pull_requests": "write"}),
            "resolve-token",
        ),
    ] {
        let response =
            if token == "resolve-token" && matches!(outcome, GitHubResolution::TokenDenied) {
                ResponseTemplate::new(422)
                    .set_body_json(json!({"message": "Requested permission not granted"}))
            } else {
                ResponseTemplate::new(201).set_body_json(json!({
                    "token": token, "expires_at": "2099-01-01T00:00:00Z"
                }))
            };
        Mock::given(method("POST"))
            .and(path(GITHUB_INSTALLATION_TOKENS))
            .and(header("authorization", "Bearer app-jwt"))
            .and(body_json(
                json!({"repositories": ["widgets"], "permissions": permissions}),
            ))
            .respond_with(response)
            .expect(1)
            .mount(server)
            .await;
    }
}

fn github_graphql(operation: &str, variables: &Value, token: &str) -> MockBuilder {
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(header("authorization", token))
        .and(body_partial_json(
            json!({"operationName": operation, "variables": variables}),
        ))
}

fn github_inventory() -> MockBuilder {
    github_graphql(
        "ReviewThreads",
        &json!({"owner": "alice", "repo": "widgets", "number": 42, "after": null}),
        GITHUB_TOKEN,
    )
}

fn github_inventory_response(nodes: &[Value], head: &str, base: &str) -> ResponseTemplate {
    ok(json!({"data": {"repository": {"pullRequest": {
        "headRefOid": head, "baseRefOid": base, "state": "OPEN",
        "reviewThreads": {"nodes": nodes, "totalCount": nodes.len(),
            "pageInfo": {"hasNextPage": false, "endCursor": null}}
    }}}}))
}

async fn get(server: &MockServer, endpoint: &str, body: Value) {
    Mock::given(method("GET"))
        .and(path(endpoint))
        .respond_with(ok(body))
        .mount(server)
        .await;
}

async fn mount_forgejo_thread(
    server: &MockServer,
    posted: &Value,
    comment: &Value,
    resolved: Arc<AtomicBool>,
) {
    assert_eq!(comment["new_position"], 1);
    forgejo_inventory()
        .respond_with(
            ok(json!([{"id": 1, "comments_count": 1, "commit_id": posted["commit_id"]}]))
                .insert_header("x-total-count", "1"),
        )
        .mount(server)
        .await;
    let open = json!({
        "id": 10, "user": {"id": 42}, "pull_request_review_id": 1,
        "body": comment["body"], "path": comment["path"], "position": comment["new_position"],
        "original_position": 0, "commit_id": posted["commit_id"], "resolver": null,
        "created_at": "2026-11-20T00:00:00Z"
    });
    let mut closed = open.clone();
    closed["resolver"] = json!({"id": 42});
    Mock::given(method("GET"))
        .and(path(FORGEJO_COMMENTS))
        .respond_with(thread_readback(
            &resolved,
            ok(json!([open])),
            ok(json!([closed])),
        ))
        .expect(3)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(FORGEJO_RESOLVE))
        .respond_with(move |_: &Request| {
            resolved.store(true, Ordering::SeqCst);
            ok(closed.clone())
        })
        .expect(1)
        .mount(server)
        .await;
}

async fn mount_github_thread(
    server: &MockServer,
    posted: &Value,
    comment: &Value,
    head: &str,
    base: &str,
    resolved: Arc<AtomicBool>,
    outcome: GitHubResolution,
) {
    assert_eq!(comment["line"], 1);
    assert_eq!(comment["side"], "RIGHT");
    let open = json!({
        "id": "thread-1", "isResolved": false, "path": comment["path"],
        "isOutdated": true, "line": null, "diffSide": comment["side"],
        "comments": {"totalCount": 1, "pageInfo": {"hasNextPage": false, "endCursor": null},
            "nodes": [{"id": "root-10", "body": comment["body"], "path": comment["path"],
                "author": {"__typename": "Bot", "databaseId": 77}, "replyTo": null,
                "originalCommit": {"oid": posted["commit_id"]}, "originalLine": comment["line"]}]}
    });
    let mut human = open.clone();
    human["id"] = json!("human-thread");
    human["comments"]["nodes"][0]["id"] = json!("human-root");
    human["comments"]["nodes"][0]["author"] = json!({"__typename": "User", "databaseId": 88});
    let mut closed = open.clone();
    closed["isResolved"] = json!(true);
    let readback = match outcome {
        GitHubResolution::ReadbackFailed => ResponseTemplate::new(503),
        GitHubResolution::Denied
        | GitHubResolution::Granted
        | GitHubResolution::SnapshotChanged
        | GitHubResolution::TokenDenied => {
            github_inventory_response(&[closed, human.clone()], head, base)
        }
    };
    let nodes = [open, human];
    let inventory = github_inventory_response(&nodes, head, base);
    let response = thread_readback(&resolved, inventory.clone(), readback);
    let changed = github_inventory_response(&nodes, "new-head", base);
    let inventoried = AtomicBool::new(false);
    github_inventory()
        .respond_with(move |request: &Request| {
            if matches!(outcome, GitHubResolution::SnapshotChanged)
                && inventoried.swap(true, Ordering::SeqCst)
            {
                return changed.clone();
            }
            response.respond(request)
        })
        .expect(match outcome {
            GitHubResolution::Granted | GitHubResolution::ReadbackFailed => 3,
            GitHubResolution::Denied | GitHubResolution::SnapshotChanged => 2,
            GitHubResolution::TokenDenied => 1,
        })
        .mount(server)
        .await;
    let denial = github_resolution_denied();
    // Reproduce GitHub's response when the review token lacks Contents: write.
    github_graphql("ResolveThread", &json!({"id": "thread-1"}), GITHUB_TOKEN)
        .respond_with(denial.clone())
        .expect(0)
        .mount(server)
        .await;
    github_graphql("ResolveThread", &json!({"id": "thread-1"}), GITHUB_RESOLVE_TOKEN)
        .respond_with(move |_: &Request| match outcome {
            GitHubResolution::Granted | GitHubResolution::ReadbackFailed => {
                resolved.store(true, Ordering::SeqCst);
                ok(json!({"data": {"resolveReviewThread": {"thread": {"id": "thread-1", "isResolved": true}}}}))
            }
            GitHubResolution::Denied
            | GitHubResolution::SnapshotChanged
            | GitHubResolution::TokenDenied => denial.clone(),
        })
        .expect(u64::from(!matches!(
            outcome,
            GitHubResolution::SnapshotChanged | GitHubResolution::TokenDenied
        )))
        .mount(server)
        .await;
}

fn github_resolution_denied() -> ResponseTemplate {
    ok(json!({"data": {"resolveReviewThread": null}, "errors": [
        {"type": "FORBIDDEN", "message": "Resource not accessible by integration"}
    ]}))
}

fn thread_readback(
    resolved: &Arc<AtomicBool>,
    open: ResponseTemplate,
    closed: ResponseTemplate,
) -> impl wiremock::Respond {
    let readback = Arc::clone(resolved);
    move |_: &Request| {
        if readback.load(Ordering::SeqCst) {
            closed.clone()
        } else {
            open.clone()
        }
    }
}

fn posted_reviews(requests: &[Request], forge: Forge) -> Vec<Value> {
    requests
        .iter()
        .filter(|request| {
            request.method.as_str() == "POST" && request.url.path() == forge.reviews_path()
        })
        .map(|request| request.body_json().unwrap())
        .collect()
}

#[tokio::test]
async fn forgejo_native_eof_revert_posts_approval() {
    assert_native_eof_revert(Forge::Forgejo).await;
}

#[tokio::test]
async fn github_native_eof_revert_posts_approval() {
    assert_native_eof_revert(Forge::GitHub(GitHubResolution::Granted)).await;
}

#[tokio::test]
async fn github_native_eof_revert_does_not_approve_a_denied_resolution() {
    assert_native_eof_revert(Forge::GitHub(GitHubResolution::Denied)).await;
}

#[tokio::test]
async fn github_native_eof_revert_does_not_approve_when_readback_fails() {
    assert_native_eof_revert(Forge::GitHub(GitHubResolution::ReadbackFailed)).await;
}

#[tokio::test]
async fn github_native_eof_revert_does_not_resolve_on_a_changed_head() {
    assert_native_eof_revert(Forge::GitHub(GitHubResolution::SnapshotChanged)).await;
}

#[tokio::test]
async fn github_native_eof_revert_posts_changes_requested_when_resolution_token_denied() {
    assert_native_eof_revert(Forge::GitHub(GitHubResolution::TokenDenied)).await;
}

#[expect(
    clippy::pattern_type_mismatch,
    reason = "borrow the exact number of entries without indexing"
)]
async fn assert_native_eof_revert(forge: Forge) {
    const BASELINE: &str = "const CAPACITY: u32 = 1;";
    let (pr, pushes) = pr_repo_with_pushes(
        &[(CAPACITY, BASELINE)],
        &[
            &[(CAPACITY, "const CAPACITY: u32 = 0;\n")],
            &[
                (CAPACITY, BASELINE),
                ("src/other.rs", "const OTHER: u32 = 2;\n"),
            ],
        ],
        &[("src/base.rs", "const BASE: u32 = 3;\n")],
    );
    let [original, restored] = pushes.as_slice() else {
        panic!("expected two PR pushes")
    };
    let server = MockServer::start().await;
    // Keep PR metadata and clone transport deterministic. The three review
    // operations below go through the real adapters, not the recording fake.
    let host = RecordingReviewHost {
        native_reviews: Some(forge.host(&server).await),
        ..RecordingReviewHost::default()
            .with_head_clone_url(&pr.url)
            .with_pr_base_sha(&pr.base_sha)
    };
    let post_review = Mock::given(method("POST")).and(path(forge.reviews_path()));
    match forge {
        Forge::Forgejo => post_review,
        Forge::GitHub(_) => post_review.and(header("authorization", GITHUB_TOKEN)),
    }
    .respond_with(ok(json!({"id": 1, "state": "COMMENT"})))
    .expect(2)
    .mount(&server)
    .await;
    let empty = match forge {
        Forge::Forgejo => forgejo_inventory().respond_with(ok(json!([]))),
        Forge::GitHub(_) => {
            github_inventory().respond_with(github_inventory_response(&[], original, &pr.base_sha))
        }
    }
    .mount_as_scoped(&server)
    .await;
    let history = InMemoryReviewHistory::new();
    host.set_pr_head_sha(original);
    let initial_llm = router_with(Arc::new(CannedProvider::new(vec![
        r#"{"summary":"Capacity is zero.","findings":[{"path":"src/capacity.rs","line_start":1,"severity":"error","message":"Capacity must be nonzero."}]}"#,
    ])));
    run_review_job(
        &host,
        &initial_llm,
        "",
        "",
        &history,
        None,
        None,
        None,
        job_at(original),
    )
    .await;
    drop(empty);

    let initial_posts = posted_reviews(&server.received_requests().await.unwrap(), forge);
    let [finding] = initial_posts.as_slice() else {
        panic!("expected one original review: {initial_posts:?}")
    };
    assert_eq!(finding["event"], "REQUEST_CHANGES");
    assert_eq!(finding["commit_id"], original.as_str());
    let [comment] = finding["comments"].as_array().unwrap().as_slice() else {
        panic!("expected one inline finding: {finding:?}")
    };
    assert_eq!(comment["path"], CAPACITY);
    // Simulate persisted native coordinates from the actual first review POST;
    // don't supply a portable anchor or re-create the finding's body/footer.
    forge
        .mount_original_inventory(&server, finding, restored, &pr.base_sha)
        .await;
    host.set_pr_head_sha(restored);
    let llm = router_with(Arc::new(CannedProvider::new(vec![
        r#"{"addressed":true,"evidence":"const CAPACITY: u32 = 0;","source":"restored"}"#,
        r#"{"summary":"ok","findings":[]}"#,
    ])));
    run_review_job(
        &host,
        &llm,
        "",
        "",
        &history,
        None,
        None,
        None,
        job_at(restored),
    )
    .await;

    let requests = server.received_requests().await.unwrap();
    assert_follow_up(&requests, forge, restored);
    server.verify().await;
}

#[expect(
    clippy::pattern_type_mismatch,
    reason = "borrow the follow-up from the two reviews"
)]
fn assert_follow_up(requests: &[Request], forge: Forge, restored: &str) {
    let posted = posted_reviews(requests, forge);
    let [_, follow_up] = posted.as_slice() else {
        panic!("expected one follow-up review: {posted:?}")
    };
    assert_eq!(follow_up["commit_id"], restored);
    assert_eq!(
        follow_up["event"],
        forge.follow_up_verdict(),
        "follow-up review: {follow_up}"
    );
    match forge {
        Forge::GitHub(
            GitHubResolution::Denied
            | GitHubResolution::ReadbackFailed
            | GitHubResolution::SnapshotChanged
            | GitHubResolution::TokenDenied,
        ) => {
            assert!(follow_up["body"]
                .as_str()
                .unwrap()
                .contains("could not confirm"));
        }
        Forge::Forgejo | Forge::GitHub(GitHubResolution::Granted) => {
            assert_resolution_before_approval(requests, forge);
        }
    }
    if let Forge::GitHub(outcome) = forge {
        let mut elevated = requests
            .iter()
            .filter(|request| header("authorization", GITHUB_RESOLVE_TOKEN).matches(request));
        if !matches!(
            outcome,
            GitHubResolution::SnapshotChanged | GitHubResolution::TokenDenied
        ) {
            let resolution = elevated
                .next()
                .expect("one elevated request for resolution");
            assert!(path("/graphql").matches(resolution));
            assert!(body_partial_json(
                json!({"operationName": "ResolveThread", "variables": {"id": "thread-1"}})
            )
            .matches(resolution));
        }
        assert!(elevated.next().is_none(), "no other elevated requests");
    }
}

fn assert_resolution_before_approval(requests: &[Request], forge: Forge) {
    let approval_index = requests
        .iter()
        .rposition(|request| {
            request.method.as_str() == "POST" && request.url.path() == forge.reviews_path()
        })
        .unwrap();
    let resolve_index = requests
        .iter()
        .position(|request| match forge {
            Forge::Forgejo => request.url.path() == FORGEJO_RESOLVE,
            Forge::GitHub(_) => {
                path("/graphql").matches(request)
                    && body_partial_json(json!({"operationName": "ResolveThread"})).matches(request)
            }
        })
        .unwrap();
    assert!(
        resolve_index < approval_index,
        "must resolve before posting approval"
    );
    assert!(
        requests[resolve_index..approval_index]
            .iter()
            .skip(1)
            .any(|request| match forge {
                Forge::Forgejo => request.url.path() == FORGEJO_COMMENTS,
                Forge::GitHub(_) =>
                    path("/graphql").matches(request)
                        && body_partial_json(json!({"operationName": "ReviewThreads"}))
                            .matches(request),
            }),
        "must read back the resolution before posting approval"
    );
}
