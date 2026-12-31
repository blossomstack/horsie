use std::path::PathBuf;
use horsie_api::pages::{PageBlockResponse, PageResponseEntry, PageStatus};
use horsie_client::TiClient;
use horsie_extensions::{ChoiceKind, ChoiceOption, PageBlock, PageSection};
use horsie_server::{ServerConfig, start_server};
use uuid::Uuid;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sample_sections() -> Vec<PageSection> {
    vec![PageSection {
        id: "sec-1".to_string(),
        title: "Decisions".to_string(),
        blocks: vec![PageBlock::Choice {
            id: "ch-1".to_string(),
            title: "Ship it?".to_string(),
            description: None,
            kind: ChoiceKind::Single,
            options: vec![
                ChoiceOption {
                    id: "yes".to_string(),
                    label: "Yes".to_string(),
                    description: None,
                    default: true,
                },
                ChoiceOption {
                    id: "no".to_string(),
                    label: "No".to_string(),
                    description: None,
                    default: false,
                },
            ],
            allow_note: true,
            required: true,
        }],
    }]
}

#[tokio::test]
async fn client_pages_crud_save_submit_reopen_delete() {
    let dir = TempDir::new("ti-client-pages");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");

    let space = handle.state.store.create_space("PagesClient").unwrap();
    let session = handle
        .state
        .store
        .create_session_in_space(
            &space.id,
            Some("Page Owner".to_string()),
            "vertex",
            "gemini-2.5-pro",
        )
        .unwrap();

    let created = handle
        .state
        .store
        .create_page(
            &space.id,
            &session.id,
            "Release Review",
            "Check decisions",
            sample_sections(),
        )
        .unwrap();

    let client =
        TiClient::new(handle.base_url(), Some("test-token".to_string())).expect("create client");

    // list_pages (unfiltered & filtered)
    let all = client
        .list_pages(&space.id, None, None)
        .await
        .expect("list_pages");
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].id, created.id);
    assert_eq!(all[0].status, PageStatus::Open);
    assert_eq!(all[0].choice_count, 1);
    assert_eq!(all[0].answered_count, 0);

    let filtered = client
        .list_pages(&space.id, Some(&session.id), Some("open"))
        .await
        .expect("list_pages filtered");
    assert_eq!(filtered.len(), 1);

    let empty = client
        .list_pages(&space.id, Some(&session.id), Some("submitted"))
        .await
        .expect("list_pages submitted empty");
    assert!(empty.is_empty());

    // get_page
    let fetched = client.get_page(&created.id).await.expect("get_page");
    assert_eq!(fetched.id, created.id);
    assert_eq!(fetched.title, "Release Review");
    assert_eq!(fetched.sections.len(), 1);

    // save_page_responses
    let draft_entries = vec![PageResponseEntry::new(
        "ch-1".to_string(),
        PageBlockResponse::new(
            Some(vec!["yes".to_string()]),
            None,
            None,
            Some("looks good".to_string()),
            None,
        ),
    )];
    let saved = client
        .save_page_responses(&created.id, draft_entries.clone())
        .await
        .expect("save_page_responses");
    assert_eq!(saved.status, PageStatus::Open);
    assert_eq!(saved.responses.len(), 1);
    assert_eq!(
        saved.responses[0].response.selected,
        Some(vec!["yes".to_string()])
    );

    // submit_page (with notify_session = false so we don't spin up a turn in this test)
    let submitted = client
        .submit_page(&created.id, Some(draft_entries), Some(false))
        .await
        .expect("submit_page");
    assert_eq!(submitted.page.status, PageStatus::Submitted);
    assert!(!submitted.notified_session);
    assert!(submitted.page.submitted_at.is_some());

    // reopen_page
    let reopened = client
        .reopen_page(&created.id)
        .await
        .expect("reopen_page");
    assert_eq!(reopened.status, PageStatus::Open);

    // archive_page (soft: page still listed)
    let archived = client
        .archive_page(&created.id)
        .await
        .expect("archive_page");
    assert_eq!(archived.status, PageStatus::Archived);
    let listed = client
        .list_pages(&space.id, None, None)
        .await
        .expect("list_pages after archive");
    assert!(listed.iter().any(|p| p.id == created.id));

    // delete_page
    let deleted = client
        .delete_page(&created.id)
        .await
        .expect("delete_page");
    assert!(deleted.ok);

    let after = client
        .list_pages(&space.id, None, None)
        .await
        .expect("list_pages after delete");
    assert!(after.is_empty());

    // download_page_asset
    let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec();
    let page_id = Uuid::new_v4().to_string();
    let asset_id = Uuid::new_v4().to_string();
    handle
        .state
        .store
        .create_page_with_id_and_assets(
            &page_id,
            &space.id,
            &session.id,
            "Image Page",
            "",
            vec![PageSection {
                id: "sec-1".to_string(),
                title: "Visuals".to_string(),
                blocks: vec![PageBlock::Image {
                    id: "img-1".to_string(),
                    asset_url: format!("/api/v1/pages/{page_id}/assets/{asset_id}"),
                    mime_type: Some("image/png".to_string()),
                    caption: Some("Preview".to_string()),
                    alt: None,
                }],
            }],
            vec![horsie_extensions::PendingPageAsset {
                id: asset_id.clone(),
                mime_type: "image/png".to_string(),
                bytes: png_bytes.clone(),
                sha256: "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
                    .to_string(),
            }],
        )
        .unwrap();

    let (downloaded, mime) = client
        .download_page_asset(&page_id, &asset_id)
        .await
        .expect("download_page_asset");
    assert_eq!(downloaded, png_bytes);
    assert_eq!(mime, "image/png");

    assert!(
        client
            .download_page_asset("wrong-page", &asset_id)
            .await
            .is_err()
    );

    let _ = handle.shutdown().await;
}
