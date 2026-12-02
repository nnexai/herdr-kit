use herdr_share::capture::{export_bundle_text, format_feedback_prompt};
use herdr_share::client::{ShareClient, ws_recv, ws_send};
use herdr_share::model::{
    AnchorType, ArtifactInput, ArtifactKind, BundleDetailResponse, BundleStatus, Comment,
    CommentAnchor, CreateCommentRequest, PingRequest, PublishBundleRequest, PublishRevisionRequest,
    RepoContext, ResolveCommentRequest, ReviewState, SubmitReviewRequest, WsMessage, encode_base64,
    extract_jira_key, gitlab_base_from_remote, parse_markdown_sections, rewrite_repo_links,
    scan_and_redact_secrets,
};
use herdr_share::server::{ServerConfig, bind_server, serve_loop};
use herdr_share::skill::install_skill;
use herdr_share::storage::{LocalStore, ServerStore};
use std::time::Duration;
use tempfile::tempdir;

#[test]
fn pure_helpers_work_cleanly() {
    assert_eq!(
        extract_jira_key("feat/PLAT-412-redis-sessions"),
        Some("PLAT-412".into())
    );
    assert_eq!(extract_jira_key("main"), None);

    assert_eq!(
        gitlab_base_from_remote("git@gitlab.corp.internal:platform/gateway.git"),
        Some("https://gitlab.corp.internal/platform/gateway".into())
    );
    assert_eq!(
        gitlab_base_from_remote("https://user:pass@gitlab.corp.internal/team/app.git"),
        Some("https://gitlab.corp.internal/team/app".into())
    );

    let md = "# Title\nSee `crates/foo/src/main.rs:12-30` and `file:///repo/src/lib.rs#L5`.\n```\n`crates/ignored/a.rs:1`\n```\n## Next Step\nDetails here.\n";
    let rewritten = rewrite_repo_links(md, Some("/repo"));
    assert!(rewritten.contains("[`crates/foo/src/main.rs:12-30`](repo://crates/foo/src/main.rs#L12-30)"));
    assert!(rewritten.contains("repo://src/lib.rs#L5"));
    // Code fence contents stay untouched
    assert!(rewritten.contains("```\n`crates/ignored/a.rs:1`\n```"));

    let sections = parse_markdown_sections(&rewritten);
    assert_eq!(sections.len(), 2);
    assert_eq!(sections[0].id, "title");
    assert_eq!(sections[1].id, "next-step");

    let (clean, count) = scan_and_redact_secrets("token=glpat-supersecret1234567890 ok", true);
    assert_eq!(count, 1);
    assert!(clean.contains("[REDACTED:GITLAB_TOKEN]"));
    assert!(!clean.contains("supersecret"));
}

#[tokio::test]
async fn end_to_end_relay_bundles_revisions_comments_and_live_pair_review() {
    let srv_dir = tempdir().unwrap();
    let local_dir = tempdir().unwrap();

    let store = ServerStore::open(srv_dir.path().to_path_buf()).unwrap();
    let (addr, state, listener) = bind_server(
        store,
        ServerConfig {
            bind: "127.0.0.1:0".into(),
            public_url: None,
            token: Some("secret-team-token".into()),
        },
    )
    .await
    .unwrap();

    let server_task = tokio::spawn(async move {
        let _ = serve_loop(state, listener).await;
    });

    let base_url = format!("http://{addr}");

    // 1. Unauthorized client is rejected on API endpoints
    let unauth = ShareClient::new(&base_url, None);
    let (code, _) = unauth.request("GET", "/api/v1/bundles", None).await.unwrap();
    assert_eq!(code, 401);

    // 2. Authorized client passes health + peers
    let client = ShareClient::new(&base_url, Some("secret-team-token".into()));
    let health: serde_json::Value = client.get_json("/api/v1/health").await.unwrap();
    assert_eq!(health["status"], "ok");

    // 3. Connect two live WebSocket peers (@alice and @bob)
    let mut ws_alice = client.connect_ws("@alice", "laptop-a").await.unwrap();
    let mut ws_bob = client.connect_ws("@bob", "laptop-b").await.unwrap();

    let w_a = tokio::time::timeout(Duration::from_secs(3), ws_recv(&mut ws_alice))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(w_a, WsMessage::Welcome { .. }));

    let w_b = tokio::time::timeout(Duration::from_secs(3), ws_recv(&mut ws_bob))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(w_b, WsMessage::Welcome { .. }));

    // 4. Publish multi-artifact bundle (Markdown w/ secret + Mermaid -> auto SVG + Diff) targeted to @bob
    let plan_v1 = "# Plan\n\n## Overview\nTouch `crates/api/src/handler.rs:42`.\nToken leak test: glpat-abcdef1234567890\n\n## Risks\nLow risk.\n";
    let mmd = "flowchart LR\n  A[Client] --> B[Relay]\n  B --> C[Herdr]\n";
    let diff = "--- a/foo.rs\n+++ b/foo.rs\n@@ -1,1 +1,2 @@\n fn a() {}\n+fn b() {}\n";

    let pub_req = PublishBundleRequest {
        title: "PLAT-99: Relay Prototype".into(),
        summary: "Multi-artifact plan bundle test".into(),
        author: "@alice".into(),
        recipients: vec!["@bob".into()],
        context: RepoContext {
            repo_name: Some("gateway".into()),
            repo_root: Some("/work/gateway".into()),
            branch: Some("feat/PLAT-99-relay".into()),
            base_sha: Some("abc1234def56".into()),
            jira_key: Some("PLAT-99".into()),
            gitlab_base_url: Some("https://gitlab.corp.internal/platform/gateway".into()),
            source_terminal: Some("t3".into()),
            ..Default::default()
        },
        note: Some("v1 draft".into()),
        artifacts: vec![
            ArtifactInput {
                name: "plan.md".into(),
                label: "Implementation Plan".into(),
                kind: ArtifactKind::Markdown,
                primary: Some(true),
                source_path: None,
                content_base64: encode_base64(plan_v1.as_bytes()),
            },
            ArtifactInput {
                name: "arch.mmd".into(),
                label: "Architecture".into(),
                kind: ArtifactKind::Mermaid,
                primary: Some(false),
                source_path: None,
                content_base64: encode_base64(mmd.as_bytes()),
            },
            ArtifactInput {
                name: "changes.diff".into(),
                label: "Proposed Diff".into(),
                kind: ArtifactKind::Diff,
                primary: Some(false),
                source_path: None,
                content_base64: encode_base64(diff.as_bytes()),
            },
        ],
        redact_secrets: true,
    };

    let mut detail: BundleDetailResponse = client.post_json("/api/v1/bundles", &pub_req).await.unwrap();
    let bundle_id = detail.bundle.id.clone();
    assert_eq!(detail.rev, 1);
    assert_eq!(detail.bundle.redacted_secrets, 1);
    // 3 input artifacts + 1 auto-rendered SVG companion for Mermaid = 4
    assert_eq!(detail.artifacts.len(), 4);
    let plan_art = detail
        .artifacts
        .iter()
        .find(|a| a.meta.name == "plan.md")
        .unwrap();
    assert!(plan_art.text.as_deref().unwrap().contains("[REDACTED:GITLAB_TOKEN]"));
    assert!(plan_art.text.as_deref().unwrap().contains("repo://crates/api/src/handler.rs#L42"));
    assert!(detail.artifacts.iter().any(|a| a.meta.kind == ArtifactKind::Svg));

    // Verify @bob receives real-time BundleShared over WebSocket!
    let mut bob_got_share = false;
    for _ in 0..6 {
        if let Ok(Ok(Some(msg))) = tokio::time::timeout(Duration::from_secs(2), ws_recv(&mut ws_bob)).await {
            if let WsMessage::BundleShared { bundle, .. } = msg {
                if bundle.id == bundle_id {
                    bob_got_share = true;
                    break;
                }
            }
        }
    }
    assert!(bob_got_share, "@bob should receive real-time BundleShared notification");

    // 5. Materialize bundle locally
    let local = LocalStore::open(local_dir.path()).unwrap();
    let cache_dir = local
        .materialize_bundle(&bundle_id, detail.rev, &mut detail.artifacts)
        .unwrap();
    assert!(cache_dir.exists());
    assert!(detail.artifacts.iter().all(|a| a.local_path.is_some()));

    // 6. Live Pair Review: both join room, Alice sends PresenceFocus -> Bob receives it!
    ws_send(&mut ws_alice, &WsMessage::RoomJoin { bundle_id: bundle_id.clone() })
        .await
        .unwrap();
    ws_send(&mut ws_bob, &WsMessage::RoomJoin { bundle_id: bundle_id.clone() })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let plan_art_id = detail
        .artifacts
        .iter()
        .find(|a| a.meta.name == "plan.md")
        .unwrap()
        .meta
        .id
        .clone();

    ws_send(
        &mut ws_alice,
        &WsMessage::PresenceFocus {
            bundle_id: bundle_id.clone(),
            peer_id: None,
            handle: None,
            artifact_id: Some(plan_art_id.clone()),
            section_id: Some("risks".into()),
            line: Some(7),
        },
    )
    .await
    .unwrap();

    let mut bob_got_focus = false;
    for _ in 0..8 {
        if let Ok(Ok(Some(msg))) = tokio::time::timeout(Duration::from_secs(2), ws_recv(&mut ws_bob)).await {
            if let WsMessage::PresenceFocus {
                bundle_id: bid,
                handle: Some(h),
                section_id: Some(sec),
                ..
            } = msg
            {
                if bid == bundle_id && h == "@alice" && sec == "risks" {
                    bob_got_focus = true;
                    break;
                }
            }
        }
    }
    assert!(bob_got_focus, "@bob should receive live PresenceFocus from @alice");

    // 7. Bob posts an anchored comment, requests changes, then Alice formats agent prompt
    let comment: Comment = client
        .post_json(
            &format!("/api/v1/bundles/{bundle_id}/comments"),
            &CreateCommentRequest {
                author: "@bob".into(),
                body: "Add a circuit breaker threshold to Risks.".into(),
                rev: Some(1),
                anchor: CommentAnchor {
                    anchor_type: AnchorType::Section,
                    artifact_id: Some(plan_art_id.clone()),
                    section_id: Some("risks".into()),
                    line: Some(7),
                    quote: Some("Low risk.".into()),
                },
                parent_id: None,
            },
        )
        .await
        .unwrap();
    assert!(!comment.resolved);

    let review_resp: serde_json::Value = client
        .post_json(
            &format!("/api/v1/bundles/{bundle_id}/review"),
            &SubmitReviewRequest {
                author: "@bob".into(),
                state: ReviewState::ChangesRequested,
                note: Some("One minor risk note".into()),
                rev: Some(1),
            },
        )
        .await
        .unwrap();
    assert_eq!(review_resp["status"], "changes_requested");

    let fetched: BundleDetailResponse = client
        .get_json(&format!("/api/v1/bundles/{bundle_id}"))
        .await
        .unwrap();
    let prompt = format_feedback_prompt(&fetched, true);
    assert!(prompt.contains("Add a circuit breaker threshold"));
    assert!(prompt.contains("§ risks"));

    // 8. Alice publishes v2 and resolves comment; verify rev_diff is computed
    let plan_v2 = "# Plan\n\n## Overview\nTouch `crates/api/src/handler.rs:42`.\n\n## Risks\nCircuit breaker trips at 0.5% error rate.\n";
    let v2: BundleDetailResponse = client
        .post_json(
            &format!("/api/v1/bundles/{bundle_id}/revisions"),
            &PublishRevisionRequest {
                author: "@alice".into(),
                title: None,
                summary: None,
                note: Some("Addressed @bob's circuit breaker comment".into()),
                context: None,
                artifacts: vec![ArtifactInput {
                    name: "plan.md".into(),
                    label: "Implementation Plan".into(),
                    kind: ArtifactKind::Markdown,
                    primary: Some(true),
                    source_path: None,
                    content_base64: encode_base64(plan_v2.as_bytes()),
                }],
                redact_secrets: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(v2.rev, 2);
    let rev2_snap = v2.bundle.revision(Some(2)).unwrap();
    let diff_prev = rev2_snap.diff_from_prev.as_ref().unwrap();
    assert_eq!(diff_prev.from_rev, 1);
    assert_eq!(diff_prev.to_rev, 2);
    let plan_diff = diff_prev
        .artifacts
        .iter()
        .find(|a| a.name == "plan.md")
        .unwrap();
    assert_eq!(plan_diff.status, "modified");
    assert!(plan_diff.unified.as_deref().unwrap().contains("Circuit breaker"));

    let resolved: Comment = client
        .post_json(
            &format!("/api/v1/bundles/{bundle_id}/comments/{}/resolve", comment.id),
            &ResolveCommentRequest {
                author: "@alice".into(),
                resolved: true,
            },
        )
        .await
        .unwrap();
    assert!(resolved.resolved);

    // 9. Bob approves & Alice pings
    let _: serde_json::Value = client
        .post_json(
            &format!("/api/v1/bundles/{bundle_id}/review"),
            &SubmitReviewRequest {
                author: "@bob".into(),
                state: ReviewState::Approved,
                note: Some("LGTM!".into()),
                rev: Some(2),
            },
        )
        .await
        .unwrap();
    let final_detail: BundleDetailResponse = client
        .get_json(&format!("/api/v1/bundles/{bundle_id}"))
        .await
        .unwrap();
    assert_eq!(final_detail.bundle.status, BundleStatus::Approved);

    let _: serde_json::Value = client
        .post_json(
            &format!("/api/v1/bundles/{bundle_id}/ping"),
            &PingRequest {
                from: "@alice".into(),
                to: vec!["@bob".into()],
                note: Some("Ready to merge".into()),
            },
        )
        .await
        .unwrap();

    // 10. Web fallback HTML viewer & Jira/Confluence/GitLab exports
    let html = client
        .get_text(&format!("/view/{bundle_id}"))
        .await
        .unwrap();
    assert!(html.contains("PLAT-99: Relay Prototype"));
    assert!(html.contains("herdr-share open"));

    let jira = export_bundle_text(&final_detail, "jira");
    assert!(jira.contains("h2. PLAT-99: Relay Prototype"));
    assert!(jira.contains("@bob"));

    let conf = export_bundle_text(&final_detail, "confluence");
    assert!(conf.contains("# PLAT-99: Relay Prototype"));

    // 11. Skill installation writes SKILL.md cleanly
    let skill_dir = tempdir().unwrap();
    let report = install_skill(Some(skill_dir.path())).unwrap();
    assert_eq!(report.installed_paths.len(), 1);
    let skill_text = std::fs::read_to_string(&report.installed_paths[0]).unwrap();
    assert!(skill_text.contains("herdr-share draft init"));

    server_task.abort();
}
