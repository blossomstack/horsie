use std::path::PathBuf;
use horsie_api::user_inbox::{UserInboxKind as ApiKind, UserInboxStatus as ApiStatus, UserInboxUrgency as ApiUrgency};
use horsie_client::TiClient;
use horsie_core::ThinkingLevel;
use horsie_extensions::{UpsertUserInboxItem, UserInboxKind, UserInboxUrgency};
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

#[tokio::test]
async fn client_user_inbox_list_resolve_and_reopen() {
    let dir = TempDir::new("ti-client-user-inbox");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");

    let space = handle.state.store.create_space("ClientInbox").unwrap();
    let bot = handle
        .state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .unwrap();

    let item = handle
        .state
        .store
        .upsert_user_inbox_item(UpsertUserInboxItem {
            space_id: space.id.clone(),
            bot_id: Some(bot.id.clone()),
            session_id: Some(bot.session_id.clone()),
            title: "Confirm rollout".to_string(),
            summary: "Ready for production".to_string(),
            kind: UserInboxKind::Approval,
            urgency: UserInboxUrgency::High,
            link: Some("ti://issue/ClientInbox/1".to_string()),
            dedup_key: Some("rollout-1".to_string()),
        })
        .unwrap();

    let client = TiClient::new(&handle.base_url(), Some("test-token".to_string())).unwrap();

    let list = client
        .list_user_inbox(Some("open"), Some(&space.id))
        .await
        .expect("list user inbox");
    assert_eq!(list.open_count, 1);
    assert_eq!(list.items.len(), 1);
    assert_eq!(list.items[0].id, item.id);
    assert_eq!(list.items[0].kind, ApiKind::Approval);
    assert_eq!(list.items[0].urgency, ApiUrgency::High);
    assert_eq!(list.items[0].status, ApiStatus::Open);
    assert_eq!(list.items[0].space_name.as_deref(), Some("ClientInbox"));

    let resolved = client
        .resolve_user_inbox_item(&item.id, "done", Some("Shipped"))
        .await
        .expect("resolve user inbox item");
    assert_eq!(resolved.status, ApiStatus::Done);
    assert_eq!(resolved.resolution_note.as_deref(), Some("Shipped"));

    let after_resolve = client
        .list_user_inbox(Some("open"), None)
        .await
        .expect("list open after resolve");
    assert_eq!(after_resolve.open_count, 0);
    assert!(after_resolve.items.is_empty());

    let reopened = client
        .reopen_user_inbox_item(&item.id)
        .await
        .expect("reopen user inbox item");
    assert_eq!(reopened.status, ApiStatus::Open);
    assert!(reopened.resolution_note.is_none());

    handle.shutdown().await.unwrap();
}
