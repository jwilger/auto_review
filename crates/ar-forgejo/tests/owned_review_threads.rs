//! Strict bot-owned review thread inventory and mutation over Forgejo REST.

#[cfg(test)]
#[expect(
    clippy::default_numeric_fallback,
    clippy::indexing_slicing,
    reason = "Wiremock JSON fixtures use small JSON numbers and known object keys"
)]
mod tests {
    use ar_forge::{OwnedReviewThread, ReviewHost as _, ReviewThreadAnchor};
    use ar_forgejo::Client;
    use core::slice;
    use serde_json::{json, Value};
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const REVIEWS: &str = "/api/v1/repos/acme/demo/pulls/7/reviews";
    const RESOLVE: &str = "/api/v1/repos/acme/demo/pulls/comments/10/resolve";
    const FINDING: &str = "\u{1f534} **Error:** (blocking) Unchecked index";

    #[tokio::test]
    #[expect(clippy::expect_used, reason = "assert public host response")]
    async fn inline_review_comments_page_without_inventory_headers() {
        let (server, client) = setup("15.0.0", json!({})).await;
        let first: Vec<_> = (1..=50)
            .map(|id| json!({"id":id, "comments_count":0}))
            .collect();
        reviews(
            &server,
            "1",
            ResponseTemplate::new(200).set_body_json(first),
        )
        .await;
        reviews(
            &server,
            "2",
            ResponseTemplate::new(200).set_body_json(json!([{"id":51}])),
        )
        .await;
        review_comments(
            &server,
            51,
            json!([comment(51, 99, 42, -9, "2026-11-20T00:00:00Z")]),
        )
        .await;
        let rows = client
            .list_inline_review_comments("acme", "demo", 7)
            .await
            .expect("inventory");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].review_id, Some(51));
        assert_eq!(rows[0].line, None);
    }

    #[tokio::test]
    #[expect(clippy::expect_used, reason = "assert public host response")]
    async fn inline_review_comments_follow_clamped_review_pages() {
        let (server, client) = setup("16.0.0", json!({})).await;
        for (page, id, links) in [
            ("1", 1, "<https://example.test/reviews?page=2>; rel=\"next\", <https://example.test/reviews?page=2>; rel=\"last\""),
            ("2", 2, "<https://example.test/reviews?page=2>; rel=\"last\""),
        ] {
            reviews(
                &server,
                page,
                ResponseTemplate::new(200)
                    .insert_header("x-total-count", "2")
                    .insert_header("Link", links)
                    .set_body_json(json!([{"id":id, "comments_count":1}])),
            )
            .await;
        }
        let mut range = root();
        range["extra_lines_count"] = json!(2);
        range["resolver"] = json!({"id":51});
        review_comments(&server, 1, json!([range])).await;
        review_comments(
            &server,
            2,
            json!([{
                "id":11, "user":{"login":"human"}, "path":"a", "position":4, "body":"reply"
            }]),
        )
        .await;
        let rows = client
            .list_inline_review_comments("acme", "demo", 7)
            .await
            .expect("inventory");
        assert_eq!(rows.len(), 2);
        let first = &rows[0];
        let second = &rows[1];
        assert_eq!(first.id, 10);
        assert_eq!(first.path, "src/lib.rs");
        assert_eq!(first.body, FINDING);
        assert_eq!(first.author, "mentions-only");
        assert_eq!(first.line, Some(8));
        assert_eq!(first.line_end, Some(10));
        assert_eq!(first.review_id, Some(1));
        assert_eq!(first.in_reply_to, None);
        assert_eq!(first.resolved, Some(true));
        assert_eq!(second.author, "human");
        assert_eq!(second.line, Some(4));
        assert_eq!(second.line_end, None);
        assert_eq!(second.review_id, Some(2));
        assert_eq!(second.resolved, Some(false));
    }

    #[expect(clippy::expect_used, reason = "failed mock setup should fail the test")]
    async fn setup(version: &str, user: Value) -> (MockServer, Client) {
        let server = MockServer::start().await;
        for (endpoint, body) in [("version", json!({"version": version})), ("user", user)] {
            Mock::given(method("GET"))
                .and(path(format!("/api/v1/{endpoint}")))
                .and(header("Authorization", "token tok"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&server)
                .await;
        }
        let client = Client::new(&server.uri(), "tok")
            .expect("client")
            .with_bot_login("mentions-only");
        (server, client)
    }

    async fn reviews(server: &MockServer, page: &str, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(REVIEWS))
            .and(query_param("page", page))
            .and(query_param("limit", "50"))
            .respond_with(response)
            .mount(server)
            .await;
    }

    async fn review_comments(server: &MockServer, review_id: u64, rows: Value) {
        Mock::given(method("GET"))
            .and(path(format!("{REVIEWS}/{review_id}/comments")))
            .and(|request: &wiremock::Request| request.url.query().is_none())
            .respond_with(ResponseTemplate::new(200).set_body_json(rows))
            .expect(1)
            .mount(server)
            .await;
    }

    fn comment(review: u64, id: u64, author: u64, line: i64, date: &str) -> Value {
        json!({
            "id": id, "user": {"id": author, "login": "mentions-only"},
            "body": FINDING, "created_at": date, "pull_request_review_id": review,
            "path": "src/lib.rs", "position": line.max(0),
            "original_position": line.saturating_neg().max(0), "resolver": null
        })
    }

    fn root() -> Value {
        comment(1, 10, 42, 8, "2026-11-20T00:00:00Z")
    }

    async fn forbid_writes(server: &MockServer) {
        for verb in ["POST", "PATCH"] {
            Mock::given(method(verb))
                .respond_with(ResponseTemplate::new(500))
                .expect(0)
                .mount(server)
                .await;
        }
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        reason = "require a verified inventory before asserting roots"
    )]
    async fn inventories_later_reviews_and_only_bot_roots_by_signed_anchor() {
        let (server, client) = setup("18.0.0", json!({"id":42, "login":"actual-bot"})).await;
        // An instance may clamp the requested page size below 50.
        for (page, rows) in [
            (
                "1",
                json!([{"id":1, "comments_count":5, "commit_id":"head"}]),
            ),
            (
                "2",
                json!([{"id":2, "comments_count":2, "commit_id":"head"}]),
            ),
            ("3", json!([])),
        ] {
            reviews(
                &server,
                page,
                ResponseTemplate::new(200).set_body_json(rows),
            )
            .await;
        }
        let mut reply = comment(1, 6, 51, 8, "2026-11-20T02:00:01+02:00");
        reply["body"] = json!("Human reply to bot root");
        let mut anchored = root();
        anchored["commit_id"] = json!("head");
        let mut blamed = comment(1, 13, 42, 12, "2026-11-20T00:00:00Z");
        blamed["commit_id"] = json!("earlier-commit");
        let mut old_side = comment(2, 20, 42, -8, "2026-11-20T00:00:00Z");
        old_side["commit_id"] = json!("head");
        let mut resolved = comment(2, 21, 42, 14, "2026-11-20T00:00:00Z");
        resolved["resolver"] = json!({"id":51});
        review_comments(
            &server,
            1,
            json!([
                reply,
                anchored,
                blamed,
                comment(1, 11, 51, -8, "2026-11-20T00:00:00Z"),
                comment(1, 12, 42, -8, "2026-11-20T00:00:00Z")
            ]),
        )
        .await;
        review_comments(&server, 2, json!([old_side, resolved])).await;
        forbid_writes(&server).await;

        let threads = client
            .unresolved_owned_review_threads("acme", "demo", 7)
            .await
            .expect("strict inventory using the PAT user ID");
        assert_eq!(threads.len(), 3);
        assert!(threads.iter().any(|thread| thread.id == "10"
            && thread.replies == ["Human reply to bot root"]
            && thread.anchor == Some(ReviewThreadAnchor::new_side("head".to_owned(), 8))
            && thread.historical_anchor
                == Some(ReviewThreadAnchor::new_side("head".to_owned(), 8))));
        for id in ["13", "20"] {
            assert!(threads.iter().any(|thread| thread.id == id
                && thread.replies.is_empty()
                && thread.anchor.is_none()
                && thread.historical_anchor.is_none()));
        }
    }

    #[tokio::test]
    #[expect(clippy::expect_used, reason = "require the exact grouped snapshot")]
    async fn inventories_and_resolves_all_blockers_at_one_native_anchor() {
        let (server, client) = setup("18.0.0", json!({"id":42})).await;
        let second =
            "\u{1f534} **Error:** (blocking) Missing input validation\n\nValidate before parsing.";
        let mut blocker = comment(1, 11, 42, 8, "2026-11-20T00:00:00Z");
        blocker["body"] = json!(second);
        let mut human = comment(1, 12, 51, 8, "2026-11-20T00:00:00Z");
        human["body"] = json!("Human discussion");
        let duplicate = comment(1, 13, 42, 8, "2026-11-20T00:00:00Z");
        reviews(
            &server,
            "1",
            ResponseTemplate::new(200)
                .insert_header("X-Total-Count", "1")
                .set_body_json(json!([{"id":1, "comments_count":4}])),
        )
        .await;
        Mock::given(method("GET"))
            .and(path(format!("{REVIEWS}/1/comments")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                blocker,
                human,
                duplicate,
                root()
            ])))
            .expect(3)
            .mount(&server)
            .await;
        let mut resolved = root();
        resolved["resolver"] = json!({"id":42});
        Mock::given(method("POST"))
            .and(path(RESOLVE))
            .respond_with(ResponseTemplate::new(200).set_body_json(resolved))
            .expect(1)
            .mount(&server)
            .await;

        let threads = client
            .unresolved_owned_review_threads("acme", "demo", 7)
            .await
            .expect("inventory the native conversation");
        let mut expected = OwnedReviewThread::new(
            "10".to_owned(),
            "src/lib.rs".to_owned(),
            FINDING.to_owned(),
            vec!["Human discussion".to_owned()],
        );
        expected.additional_findings.push(second.to_owned());
        assert_eq!(threads.as_slice(), slice::from_ref(&expected));

        let mut stale = expected.clone();
        stale.additional_findings.clear();
        stale.replies.insert(0, second.to_owned());
        stale.replies.push(FINDING.to_owned());
        client
            .resolve_owned_review_thread("acme", "demo", 7, &stale)
            .await
            .expect_err("assessing only the root is not the same snapshot");
        client
            .resolve_owned_review_thread("acme", "demo", 7, &expected)
            .await
            .expect("resolve the real root using the complete snapshot");
    }

    #[tokio::test]
    #[expect(clippy::expect_used, reason = "reject an unverifiable token identity")]
    async fn refuses_missing_numeric_identity() {
        let (server, client) = setup("18.0.0", json!({"login":"mentions-only"})).await;
        reviews(
            &server,
            "1",
            ResponseTemplate::new(200).set_body_json(json!([])),
        )
        .await;
        forbid_writes(&server).await;
        client
            .unresolved_owned_review_threads("acme", "demo", 7)
            .await
            .expect_err("the configured login cannot stand in for the numeric ID");
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        reason = "each incomplete snapshot must be rejected"
    )]
    async fn incomplete_review_or_comment_snapshots_are_errors() {
        for page_two in [
            ResponseTemplate::new(403),
            ResponseTemplate::new(200).set_body_json(json!([{"id":1, "comments_count":1}])),
        ] {
            let (server, client) = setup("18.0.0", json!({"id":42})).await;
            reviews(
                &server,
                "1",
                ResponseTemplate::new(200).set_body_json(json!([{"id":1, "comments_count":1}])),
            )
            .await;
            reviews(&server, "2", page_two).await;
            forbid_writes(&server).await;
            client
                .unresolved_owned_review_threads("acme", "demo", 7)
                .await
                .expect_err("failed or repeated pages are not a complete review listing");
        }
        for row in [json!({"id":1, "comments_count":2}), json!({"id":1})] {
            let (server, client) = setup("18.0.0", json!({"id":42})).await;
            reviews(
                &server,
                "1",
                ResponseTemplate::new(200)
                    .insert_header("X-Total-Count", "1")
                    .set_body_json(json!([row])),
            )
            .await;
            Mock::given(method("GET"))
                .and(path(format!("{REVIEWS}/1/comments")))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([root()])))
                .mount(&server)
                .await;
            client
                .unresolved_owned_review_threads("acme", "demo", 7)
                .await
                .expect_err("truncated or unverifiable per-review comment snapshot");
        }
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        reason = "assert the fixture really omits the resolver field"
    )]
    async fn missing_resolution_evidence_and_old_server_fail_closed() {
        for version in ["18.0.0", "17.0.0"] {
            let (server, client) = setup(version, json!({"id":42})).await;
            reviews(
                &server,
                "1",
                ResponseTemplate::new(200).set_body_json(json!([{"id":1, "comments_count":1}])),
            )
            .await;
            reviews(
                &server,
                "2",
                ResponseTemplate::new(200).set_body_json(json!([])),
            )
            .await;
            if version == "18.0.0" {
                let mut row = root();
                row.as_object_mut()
                    .expect("comment object")
                    .remove("resolver");
                review_comments(&server, 1, json!([row])).await;
            }
            forbid_writes(&server).await;
            client
                .unresolved_owned_review_threads("acme", "demo", 7)
                .await
                .expect_err("no native resolution evidence");
        }
    }

    #[tokio::test]
    async fn resolves_only_when_server_confirms_same_resolved_root() {
        let mut resolved = root();
        resolved["resolver"] = json!({"id":42});
        let mut wrong_root = resolved.clone();
        wrong_root["id"] = json!(11);
        for (response, success) in [
            (ResponseTemplate::new(200).set_body_json(&resolved), true),
            (ResponseTemplate::new(200).set_body_json(&wrong_root), false),
            (ResponseTemplate::new(200).set_body_json(root()), false),
            (ResponseTemplate::new(403), false),
        ] {
            let (server, client) = setup("18.0.0", json!({"id":42})).await;
            reviews(
                &server,
                "1",
                ResponseTemplate::new(200).set_body_json(json!([{"id":1, "comments_count":1}])),
            )
            .await;
            reviews(
                &server,
                "2",
                ResponseTemplate::new(200).set_body_json(json!([])),
            )
            .await;
            review_comments(&server, 1, json!([root()])).await;
            Mock::given(method("POST"))
                .and(path(RESOLVE))
                .and(header("Authorization", "token tok"))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
            let target = OwnedReviewThread::new(
                "10".to_owned(),
                "src/lib.rs".to_owned(),
                FINDING.to_owned(),
                vec![],
            );
            assert_eq!(
                client
                    .resolve_owned_review_thread("acme", "demo", 7, &target)
                    .await
                    .is_ok(),
                success
            );
        }
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        reason = "confirm the human-root target is rejected"
    )]
    async fn refuses_to_resolve_bot_reply_to_human_thread() {
        let (server, client) = setup("18.0.0", json!({"id":42})).await;
        reviews(
            &server,
            "1",
            ResponseTemplate::new(200).set_body_json(json!([{"id":1, "comments_count":2}])),
        )
        .await;
        reviews(
            &server,
            "2",
            ResponseTemplate::new(200).set_body_json(json!([])),
        )
        .await;
        review_comments(
            &server,
            1,
            json!([root(), comment(1, 9, 99, 8, "2026-11-20T00:00:00Z")]),
        )
        .await;
        forbid_writes(&server).await;
        let target = OwnedReviewThread::new(
            "10".to_owned(),
            "src/lib.rs".to_owned(),
            FINDING.to_owned(),
            vec![],
        );
        client
            .resolve_owned_review_thread("acme", "demo", 7, &target)
            .await
            .expect_err("a bot reply does not confer ownership of a human root");
    }
}
