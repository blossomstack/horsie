//! Canonical Horsie HTTP/SSE API contract types generated at build time
//! from `api/*.fl` via [`blossomstack/fluorite`](https://github.com/blossomstack/fluorite).

#[allow(clippy::too_many_arguments, dead_code)]
pub mod horsie {
    pub mod common {
        include!(concat!(env!("OUT_DIR"), "/horsie/common/mod.rs"));
    }
    pub mod comms {
        include!(concat!(env!("OUT_DIR"), "/horsie/comms/mod.rs"));
    }
    pub mod spaces {
        include!(concat!(env!("OUT_DIR"), "/horsie/spaces/mod.rs"));
    }
    pub mod sessions {
        include!(concat!(env!("OUT_DIR"), "/horsie/sessions/mod.rs"));
    }
    pub mod events {
        include!(concat!(env!("OUT_DIR"), "/horsie/events/mod.rs"));
    }
    pub mod issues {
        include!(concat!(env!("OUT_DIR"), "/horsie/issues/mod.rs"));
    }
    pub mod bots {
        include!(concat!(env!("OUT_DIR"), "/horsie/bots/mod.rs"));
    }
    pub mod settings {
        include!(concat!(env!("OUT_DIR"), "/horsie/settings/mod.rs"));
    }
    pub mod notifications {
        include!(concat!(env!("OUT_DIR"), "/horsie/notifications/mod.rs"));
    }
    pub mod pages {
        include!(concat!(env!("OUT_DIR"), "/horsie/pages/mod.rs"));
    }
    pub mod secrets {
        include!(concat!(env!("OUT_DIR"), "/horsie/secrets/mod.rs"));
    }
    pub mod user_inbox {
        include!(concat!(env!("OUT_DIR"), "/horsie/user_inbox/mod.rs"));
    }
    pub mod voice_lexicon {
        include!(concat!(env!("OUT_DIR"), "/horsie/voice_lexicon/mod.rs"));
    }
}

pub use horsie::bots;
pub use horsie::common;
pub use horsie::comms;
pub use horsie::events;
pub use horsie::issues;
pub use horsie::notifications;
pub use horsie::pages;
pub use horsie::secrets;
pub use horsie::sessions;
pub use horsie::settings;
pub use horsie::spaces;
pub use horsie::user_inbox;
pub use horsie::voice_lexicon;

#[cfg(test)]
mod tests {
    use super::*;
    use fluorite_codegen::code_gen::swift::{SwiftOptions, SwiftVisibility};
    use std::path::PathBuf;

    #[test]
    fn camel_case_json_roundtrip_for_core_contract_types() {
        let health = common::HealthResponse::new(
            "ok".to_string(),
            "0.1.0".to_string(),
            42,
            "/tmp/ti".to_string(),
            common::ServerCapabilities::new(true, true, true, true, true, true, false, true),
            None,
            None,
            None,
        );
        let json = serde_json::to_value(&health).expect("serialize health");
        assert_eq!(json["uptimeSecs"], 42);
        assert_eq!(json["dataDir"], "/tmp/ti");
        assert_eq!(json["capabilities"]["interactiveBrokers"], true);
        assert_eq!(json["capabilities"]["computerControl"], false);

        let decoded: common::HealthResponse =
            serde_json::from_value(json).expect("deserialize health");
        assert_eq!(decoded, health);

        let event = events::ServerEvent::TextDelta(events::TextDeltaEvent::new(
            "sess-1".to_string(),
            Some("space-1".to_string()),
            "hello".to_string(),
        ));
        let event_json = serde_json::to_value(&event).expect("serialize server event");
        assert_eq!(event_json["type"], "TextDelta");
        assert_eq!(event_json["value"]["sessionId"], "sess-1");
        assert_eq!(event_json["value"]["delta"], "hello");

        let decoded_event: events::ServerEvent =
            serde_json::from_value(event_json).expect("deserialize server event");
        assert_eq!(decoded_event, event);

        let target_native = common::AgentTarget::Native(common::NativeAgentTarget::new(
            "vertex".to_string(),
            "gemini-2.5-pro".to_string(),
        ));
        let target_json = serde_json::to_value(&target_native).expect("serialize target");
        assert_eq!(target_json["type"], "Native");
        assert_eq!(target_json["value"]["providerId"], "vertex");
        assert_eq!(target_json["value"]["modelId"], "gemini-2.5-pro");
        let decoded_target: common::AgentTarget =
            serde_json::from_value(target_json).expect("deserialize target");
        assert_eq!(decoded_target, target_native);

        let target_cc = common::AgentTarget::ClaudeCode(common::ClaudeCodeAgentTarget::new(Some(
            "sonnet".to_string(),
        )));
        let cc_json = serde_json::to_value(&target_cc).expect("serialize cc target");
        assert_eq!(cc_json["type"], "ClaudeCode");
        assert_eq!(cc_json["value"]["model"], "sonnet");
        let decoded_cc: common::AgentTarget =
            serde_json::from_value(cc_json).expect("deserialize cc target");
        assert_eq!(decoded_cc, target_cc);

        let probe = settings::RuntimeProbeInfo::new(
            "claude_code".to_string(),
            true,
            Some("/Users/demo/.local/bin/claude".to_string()),
            Some("2.1.354".to_string()),
            vec!["sonnet".to_string(), "opus".to_string()],
            Some("sonnet".to_string()),
            None,
        );
        let probe_resp = settings::ProbeExternalAgentsResponse::new(vec![probe]);
        let probe_json = serde_json::to_value(&probe_resp).expect("serialize probe response");
        assert_eq!(probe_json["runtimes"][0]["runtimeId"], "claude_code");
        assert_eq!(probe_json["runtimes"][0]["available"], true);
        assert_eq!(
            probe_json["runtimes"][0]["resolvedBinaryPath"],
            "/Users/demo/.local/bin/claude"
        );
        assert_eq!(probe_json["runtimes"][0]["version"], "2.1.354");
        assert!(probe_json["runtimes"][0].get("error").is_none());
        let decoded_probe: settings::ProbeExternalAgentsResponse =
            serde_json::from_value(probe_json).expect("deserialize probe response");
        assert_eq!(decoded_probe, probe_resp);

        // ExternalAgentConfig with default_thinking_level round-trip & skip_if_none
        let ext_cfg = settings::ExternalAgentConfig::new(
            true,
            "pi".to_string(),
            Some("anthropic/claude-opus-4-6".to_string()),
            Some(common::ThinkingLevel::High),
            vec!["anthropic/claude-opus-4-6".to_string()],
            vec![],
            Some(600),
        );
        let ext_json = serde_json::to_value(&ext_cfg).expect("serialize ExternalAgentConfig");
        assert_eq!(ext_json["defaultThinkingLevel"], "High");
        let decoded_ext: settings::ExternalAgentConfig =
            serde_json::from_value(ext_json).expect("deserialize ExternalAgentConfig");
        assert_eq!(decoded_ext, ext_cfg);

        let ext_none = settings::ExternalAgentConfig::new(
            false,
            "claude".to_string(),
            None,
            None,
            vec![],
            vec![],
            None,
        );
        let ext_none_json =
            serde_json::to_value(&ext_none).expect("serialize ExternalAgentConfig without defaults");
        assert!(ext_none_json.get("defaultThinkingLevel").is_none());
        assert!(ext_none_json.get("backgroundTaskTimeoutSecs").is_none());

        // SendMessageRequest with optional message_id round-trip & skip_if_none
        let send_with_id = sessions::SendMessageRequest::new(
            "hello".to_string(),
            None,
            None,
            Some("msg-client-123".to_string()),
        );
        let send_json =
            serde_json::to_value(&send_with_id).expect("serialize SendMessageRequest with id");
        assert_eq!(send_json["text"], "hello");
        assert_eq!(send_json["messageId"], "msg-client-123");
        let decoded_send: sessions::SendMessageRequest =
            serde_json::from_value(send_json).expect("deserialize SendMessageRequest with id");
        assert_eq!(decoded_send, send_with_id);

        let send_without_id =
            sessions::SendMessageRequest::new("hello".to_string(), None, None, None);
        let send_no_id_json = serde_json::to_value(&send_without_id)
            .expect("serialize SendMessageRequest without id");
        assert!(send_no_id_json.get("messageId").is_none());
        let decoded_legacy: sessions::SendMessageRequest =
            serde_json::from_value(serde_json::json!({ "text": "hello" }))
                .expect("deserialize legacy SendMessageRequest without messageId");
        assert_eq!(decoded_legacy, send_without_id);

        // UploadAttachmentResponse round-trip & FileAttachment wire compatibility
        let uploaded = sessions::UploadAttachmentResponse::new(
            "att-1".to_string(),
            "report.pdf".to_string(),
            "application/pdf".to_string(),
            1024,
            Some("/tmp/ti/attachments/sess-1/att-1-report.pdf".to_string()),
            None,
            None,
            false,
        );
        let uploaded_json =
            serde_json::to_value(&uploaded).expect("serialize UploadAttachmentResponse");
        assert_eq!(uploaded_json["mediaType"], "application/pdf");
        assert_eq!(uploaded_json["sizeBytes"], 1024);
        assert_eq!(uploaded_json["isImage"], false);
        let decoded_upload: sessions::UploadAttachmentResponse =
            serde_json::from_value(uploaded_json.clone())
                .expect("deserialize UploadAttachmentResponse");
        assert_eq!(decoded_upload, uploaded);
        let as_file: sessions::FileAttachment = serde_json::from_value(uploaded_json)
            .expect("UploadAttachmentResponse must also decode as FileAttachment");
        assert_eq!(as_file.id, "att-1");
        assert_eq!(as_file.filename, "report.pdf");
        assert_eq!(as_file.size_bytes, 1024);

        // Issue.labels optional backward-compatibility & IssueLabel round-trip
        let lbl = issues::IssueLabel::new(
            "lbl-1".to_string(),
            "space-1".to_string(),
            "bug".to_string(),
            "#d73a4a".to_string(),
            "Defect".to_string(),
            "2026-12-27T00:00:00Z".to_string(),
        );
        let issue_with_labels = issues::Issue::new(
            "iss-1".to_string(),
            "space-1".to_string(),
            1,
            "Fix bug".to_string(),
            "".to_string(),
            issues::IssueStatus::Todo,
            0,
            None,
            vec![],
            "2026-12-27T00:00:00Z".to_string(),
            "2026-12-27T00:00:00Z".to_string(),
            Some(vec![lbl]),
        );
        let issue_json = serde_json::to_value(&issue_with_labels).expect("serialize Issue");
        assert_eq!(issue_json["labels"][0]["name"], "bug");
        assert_eq!(issue_json["labels"][0]["color"], "#d73a4a");
        let decoded_issue: issues::Issue =
            serde_json::from_value(issue_json).expect("deserialize Issue with labels");
        assert_eq!(decoded_issue, issue_with_labels);

        // Legacy server payload without `labels` must decode cleanly as `None`.
        let legacy_issue: issues::Issue = serde_json::from_value(serde_json::json!({
            "id": "iss-legacy",
            "spaceId": "space-1",
            "number": 2,
            "title": "Old server issue",
            "description": "",
            "status": "Todo",
            "position": 0,
            "imagePaths": [],
            "createdAt": "2026-12-27T00:00:00Z",
            "updatedAt": "2026-12-27T00:00:00Z"
        }))
        .expect("deserialize legacy Issue without labels");
        assert_eq!(legacy_issue.labels, None);
    }

    #[test]
    fn swift_codegen_succeeds_for_all_horsie_schemas() {
        use fluorite_codegen::code_gen::fs::RealFileSystem;
        use fluorite_codegen::code_gen::swift::SwiftTemplateGenerator;
        use std::sync::Arc;

        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let api_dir = manifest_dir.join("../../api");
        let out_dir = std::env::temp_dir().join(format!(
            "horsie-api-swift-codegen-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&out_dir);

        let collected = fluorite_codegen::collect_fl_files(&[api_dir.as_path()])
            .expect("collect api/*.fl files");
        let paths: Vec<&std::path::Path> = collected.iter().map(|p| p.as_path()).collect();
        let schema = fluorite_codegen::idl::parse_to_ir(&paths)
            .expect("parse api/*.fl into Fluorite IR");

        let options = SwiftOptions::new(out_dir.to_string_lossy().into_owned())
            .with_single_file(false)
            .with_visibility(SwiftVisibility::Public);
        let generator = SwiftTemplateGenerator::new(options, Arc::new(RealFileSystem::new()));
        generator
            .generate_from_schema(&schema)
            .expect("Swift codegen for api/*.fl must succeed");

        assert!(out_dir.join("horsie/common/HealthResponse.swift").exists());
        assert!(out_dir.join("horsie/common/AgentTarget.swift").exists());
        assert!(out_dir.join("horsie/events/ServerEvent.swift").exists());
        assert!(out_dir.join("horsie/spaces/Space.swift").exists());
        assert!(out_dir.join("horsie/spaces/SpaceViewResponse.swift").exists());
        assert!(out_dir.join("horsie/sessions/Session.swift").exists());
        assert!(out_dir.join("horsie/sessions/SessionViewResponse.swift").exists());
        assert!(
            out_dir
                .join("horsie/sessions/UploadAttachmentResponse.swift")
                .exists()
        );
        assert!(out_dir.join("horsie/issues/Issue.swift").exists());
        assert!(out_dir.join("horsie/issues/IssueLabel.swift").exists());
        assert!(out_dir.join("horsie/issues/SpaceBoardResponse.swift").exists());
        assert!(out_dir.join("horsie/bots/Bot.swift").exists());
        assert!(out_dir.join("horsie/bots/BotSummary.swift").exists());
        assert!(out_dir.join("horsie/settings/Settings.swift").exists());
        assert!(out_dir.join("horsie/settings/RuntimeProbeInfo.swift").exists());
        assert!(
            out_dir
                .join("horsie/settings/ProbeExternalAgentsResponse.swift")
                .exists()
        );
        assert!(
            out_dir
                .join("horsie/notifications/NotificationsConfig.swift")
                .exists()
        );
        assert!(
            out_dir
                .join("horsie/notifications/NotificationDevice.swift")
                .exists()
        );
        assert!(
            out_dir
                .join("horsie/notifications/RegisterDeviceRequest.swift")
                .exists()
        );
        assert!(
            out_dir
                .join("horsie/notifications/TestNotificationResponse.swift")
                .exists()
        );
        assert!(out_dir.join("horsie/pages/Page.swift").exists());
        assert!(out_dir.join("horsie/pages/PageSummary.swift").exists());
        assert!(out_dir.join("horsie/pages/PageBlock.swift").exists());
        assert!(out_dir.join("horsie/pages/ImageBlock.swift").exists());
        assert!(out_dir.join("horsie/pages/SubmitPageResponse.swift").exists());
        assert!(out_dir.join("horsie/comms/InterSpaceMessage.swift").exists());
        assert!(out_dir.join("horsie/comms/InterSpaceMessageKind.swift").exists());
        assert!(out_dir.join("horsie/comms/InterSpaceMessageListResponse.swift").exists());
        assert!(out_dir.join("horsie/comms/CommsAttachment.swift").exists());
        assert!(out_dir.join("horsie/comms/UploadCommsAttachmentResponse.swift").exists());
        assert!(out_dir.join("horsie/comms/CommsFeedItem.swift").exists());
        assert!(out_dir.join("horsie/comms/CommsFeedResponse.swift").exists());
        assert!(out_dir.join("horsie/comms/SendCommsMessageRequest.swift").exists());
        assert!(out_dir.join("horsie/comms/CommsSendDelivery.swift").exists());
        assert!(out_dir.join("horsie/comms/SendCommsMessageResponse.swift").exists());
        assert!(out_dir.join("horsie/secrets/McpSecret.swift").exists());
        assert!(out_dir.join("horsie/secrets/McpSecretListResponse.swift").exists());
        assert!(out_dir.join("horsie/secrets/UpsertMcpSecretRequest.swift").exists());
        assert!(out_dir.join("horsie/secrets/McpSecretAuditEntry.swift").exists());
        assert!(out_dir.join("horsie/user_inbox/UserInboxKind.swift").exists());
        assert!(out_dir.join("horsie/user_inbox/UserInboxUrgency.swift").exists());
        assert!(out_dir.join("horsie/user_inbox/UserInboxStatus.swift").exists());
        assert!(out_dir.join("horsie/user_inbox/UserInboxItem.swift").exists());
        assert!(
            out_dir
                .join("horsie/user_inbox/UserInboxListResponse.swift")
                .exists()
        );
        assert!(
            out_dir
                .join("horsie/user_inbox/ResolveUserInboxItemRequest.swift")
                .exists()
        );
        assert!(
            out_dir
                .join("horsie/events/UserInboxUpdatedEvent.swift")
                .exists()
        );

        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn camel_case_json_roundtrip_for_mcp_secret_types() {
        let secret = secrets::McpSecret {
            space_id: "space-1".to_string(),
            name: "github.pat".to_string(),
            description: "GitHub API token".to_string(),
            origin: Some("https://api.github.com:443".to_string()),
            allow_plain_http: false,
            allow_stdio_env: false,
            source_kind: "command".to_string(),
            value_store: None,
            command_argv: Some(vec!["/usr/bin/op".to_string(), "read".to_string()]),
            command_env_keys: Some(vec!["OP_TOKEN".to_string()]),
            command_env_refs: Some(
                [("OP_TOKEN".to_string(), "op.bootstrap".to_string())]
                    .into_iter()
                    .collect(),
            ),
            source_set_at: Some("2027-01-02T00:00:00Z".to_string()),
            command_timeout_secs: Some(10),
            command_ttl_secs: Some(300),
            state: "ok".to_string(),
            error_code: None,
            last_resolved_at: None,
            referenced_by: vec![secrets::McpSecretReference {
                scope_id: "space:space-1".to_string(),
                server_name: "github".to_string(),
                url: Some("https://api.github.com/mcp".to_string()),
            }],
            created_at: "2027-01-02T00:00:00Z".to_string(),
            updated_at: "2027-01-02T00:00:00Z".to_string(),
            updated_by: "user:ui".to_string(),
        };
        let list = secrets::McpSecretListResponse {
            secrets: vec![secret],
            value_store: "keyring".to_string(),
        };
        let json = serde_json::to_value(&list).expect("serialize McpSecretListResponse");
        assert_eq!(json["secrets"][0]["spaceId"], "space-1");
        assert_eq!(json["secrets"][0]["allowStdioEnv"], false);
        assert_eq!(json["secrets"][0]["commandEnvKeys"][0], "OP_TOKEN");
        assert_eq!(json["secrets"][0]["referencedBy"][0]["serverName"], "github");
        assert!(json["secrets"][0].get("errorCode").is_none());
        assert_eq!(json["valueStore"], "keyring");
        let decoded: secrets::McpSecretListResponse =
            serde_json::from_value(json).expect("deserialize McpSecretListResponse");
        assert_eq!(decoded, list);

        let req: secrets::SetMcpSecretCommandRequest = serde_json::from_value(serde_json::json!({
            "argv": ["op", "read", "op://vault/item/token"],
            "env": { "OP_SERVICE_ACCOUNT_TOKEN": "{{secret:op.bootstrap}}" },
            "timeoutSecs": 15
        }))
        .expect("deserialize SetMcpSecretCommandRequest");
        assert_eq!(req.timeout_secs, Some(15));
        assert_eq!(req.ttl_secs, None);
    }

    #[test]
    fn camel_case_json_roundtrip_for_user_inbox_types() {
        let item = user_inbox::UserInboxItem::new(
            "item-1".to_string(),
            "space-1".to_string(),
            Some("HorsieDev".to_string()),
            Some("🧭".to_string()),
            Some("space-bot-1".to_string()),
            Some("sess-1".to_string()),
            "Approve deploy".to_string(),
            "Ready to ship".to_string(),
            user_inbox::UserInboxKind::Approval,
            user_inbox::UserInboxUrgency::High,
            user_inbox::UserInboxStatus::Open,
            Some("ti://page/p1".to_string()),
            None,
            Some("deploy-1".to_string()),
            "2026-12-29T00:00:00Z".to_string(),
            "2026-12-29T00:00:00Z".to_string(),
            None,
            None,
            Some(sessions::ApprovalRequest::new(
                "appr-1".to_string(),
                "sess-1".to_string(),
                "tc-1".to_string(),
                "bash".to_string(),
                serde_json::json!({ "command": "cargo test" }),
                "Needs approval".to_string(),
                common::PolicyDecisionSource::Rule,
            )),
            None,
            Some("2026-12-29T00:09:30Z".to_string()),
            Some(user_inbox::UserInboxItemType::Question),
            Some(vec![user_inbox::UserInboxQuestion::new(
                "decision".to_string(),
                "Allow bash?".to_string(),
                vec![user_inbox::UserInboxQuestionOption::new(
                    "allow_once".to_string(),
                    "Allow once".to_string(),
                    None,
                )],
                false,
                false,
                None,
            )]),
            Some(vec![user_inbox::UserInboxAnswer::new(
                "decision".to_string(),
                vec!["allow_once".to_string()],
                vec!["Allow once".to_string()],
                Some("fine".to_string()),
                None,
            )]),
            None,
        );
        let list = user_inbox::UserInboxListResponse::new(vec![item.clone()], 1);
        let json = serde_json::to_value(&list).expect("serialize UserInboxListResponse");
        assert_eq!(json["openCount"], 1);
        assert_eq!(json["items"][0]["spaceId"], "space-1");
        assert_eq!(json["items"][0]["spaceName"], "HorsieDev");
        assert_eq!(json["items"][0]["spaceIcon"], "🧭");
        assert_eq!(json["items"][0]["dedupKey"], "deploy-1");
        assert_eq!(json["items"][0]["pendingApproval"]["id"], "appr-1");
        assert!(json["items"][0].get("pendingQuestion").is_none());
        assert_eq!(json["items"][0]["expiresAt"], "2026-12-29T00:09:30Z");
        assert!(json["items"][0].get("resolutionNote").is_none());
        // Inbox v2 wire shape (#HorsieDev/236).
        assert_eq!(json["items"][0]["itemType"], "Question");
        assert_eq!(json["items"][0]["questions"][0]["allowOther"], false);
        assert_eq!(json["items"][0]["questions"][0]["options"][0]["id"], "allow_once");
        assert!(json["items"][0]["questions"][0].get("defaultOptionIds").is_none());
        assert_eq!(json["items"][0]["answers"][0]["questionId"], "decision");
        assert_eq!(json["items"][0]["answers"][0]["optionIds"][0], "allow_once");
        assert_eq!(json["items"][0]["answers"][0]["optionLabels"][0], "Allow once");
        assert_eq!(json["items"][0]["answers"][0]["otherText"], "fine");
        assert!(json["items"][0].get("legacy").is_none());
        // Back-compat: an item from an older server (no v2 fields) still decodes.
        let mut old = json["items"][0].clone();
        for key in ["itemType", "questions", "answers", "legacy"] {
            old.as_object_mut().unwrap().remove(key);
        }
        let old_item: user_inbox::UserInboxItem =
            serde_json::from_value(old).expect("deserialize pre-v2 UserInboxItem");
        assert!(old_item.item_type.is_none() && old_item.questions.is_none());
        let decoded: user_inbox::UserInboxListResponse =
            serde_json::from_value(json).expect("deserialize UserInboxListResponse");
        assert_eq!(decoded, list);

        let ev = events::ServerEvent::UserInboxUpdated(events::UserInboxUpdatedEvent::new(
            Some("item-1".to_string()),
            Some("space-1".to_string()),
            1,
            Some(item),
        ));
        let ev_json = serde_json::to_value(&ev).expect("serialize UserInboxUpdated");
        assert_eq!(ev_json["type"], "UserInboxUpdated");
        assert_eq!(ev_json["value"]["itemId"], "item-1");
        assert_eq!(ev_json["value"]["spaceId"], "space-1");
        assert_eq!(ev_json["value"]["openCount"], 1);
        assert_eq!(ev_json["value"]["item"]["expiresAt"], "2026-12-29T00:09:30Z");
        let decoded_ev: events::ServerEvent =
            serde_json::from_value(ev_json).expect("deserialize UserInboxUpdated");
        assert_eq!(decoded_ev, ev);
    }

    #[test]
    fn camel_case_json_roundtrip_for_page_image_block() {
        let block = pages::PageBlock::Image(pages::ImageBlock::new(
            "img-1".to_string(),
            "/api/v1/pages/p1/assets/a1".to_string(),
            Some("image/png".to_string()),
            Some("Concept A".to_string()),
            Some("Minimalist horsie icon".to_string()),
        ));
        let json = serde_json::to_value(&block).expect("serialize ImageBlock");
        assert_eq!(json["type"], "Image");
        assert_eq!(json["value"]["id"], "img-1");
        assert_eq!(json["value"]["assetUrl"], "/api/v1/pages/p1/assets/a1");
        assert_eq!(json["value"]["mimeType"], "image/png");
        assert_eq!(json["value"]["caption"], "Concept A");
        assert_eq!(json["value"]["alt"], "Minimalist horsie icon");
        let decoded: pages::PageBlock =
            serde_json::from_value(json).expect("deserialize ImageBlock");
        assert_eq!(decoded, block);

        let minimal = pages::PageBlock::Image(pages::ImageBlock::new(
            "img-2".to_string(),
            "/api/v1/pages/p1/assets/a2".to_string(),
            None,
            None,
            None,
        ));
        let min_json = serde_json::to_value(&minimal).expect("serialize minimal ImageBlock");
        assert!(min_json["value"].get("mimeType").is_none());
        assert!(min_json["value"].get("caption").is_none());
        assert!(min_json["value"].get("alt").is_none());
        let decoded_min: pages::PageBlock =
            serde_json::from_value(min_json).expect("deserialize minimal ImageBlock");
        assert_eq!(decoded_min, minimal);
    }

    #[test]
    fn camel_case_json_roundtrip_for_voice_lexicon() {
        let resp = voice_lexicon::VoiceLexiconResponse::new(
            true,
            Some("2027-01-02T14:00:00Z".to_string()),
            42,
            3,
            vec!["TinyASR".to_string(), "#HorsieDev/265".to_string()],
            vec![voice_lexicon::VoiceLexiconTerm::new(
                "TinyASR".to_string(),
                9.5,
                "space".to_string(),
            )],
            vec![voice_lexicon::VoiceConfusion::new(
                "tiny acer".to_string(),
                "TinyASR".to_string(),
                4,
            )],
        );
        let json = serde_json::to_value(&resp).expect("serialize VoiceLexiconResponse");
        assert_eq!(json["enabled"], true);
        assert_eq!(json["updatedAt"], "2027-01-02T14:00:00Z");
        assert_eq!(json["termCount"], 42);
        assert_eq!(json["confusionCount"], 3);
        assert_eq!(json["hotwords"][0], "TinyASR");
        assert_eq!(json["terms"][0]["scope"], "space");
        assert_eq!(json["confusions"][0]["intended"], "TinyASR");
        let decoded: voice_lexicon::VoiceLexiconResponse =
            serde_json::from_value(json).expect("deserialize VoiceLexiconResponse");
        assert_eq!(decoded, resp);

        let req = voice_lexicon::RecordVoiceConfusionRequest::new(
            "horse dev".to_string(),
            "HorsieDev".to_string(),
            Some("space-1".to_string()),
        );
        let req_json = serde_json::to_value(&req).expect("serialize RecordVoiceConfusionRequest");
        assert_eq!(req_json["spaceId"], "space-1");
        let decoded_req: voice_lexicon::RecordVoiceConfusionRequest =
            serde_json::from_value(req_json).expect("deserialize RecordVoiceConfusionRequest");
        assert_eq!(decoded_req, req);
    }
}
