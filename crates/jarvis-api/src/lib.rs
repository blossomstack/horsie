//! Canonical Jarvis HTTP/SSE API contract types generated at build time
//! from `api/*.fl` via [`blossomstack/fluorite`](https://github.com/blossomstack/fluorite).

#[allow(clippy::too_many_arguments, dead_code)]
pub mod jarvis {
    pub mod common {
        include!(concat!(env!("OUT_DIR"), "/jarvis/common/mod.rs"));
    }
    pub mod spaces {
        include!(concat!(env!("OUT_DIR"), "/jarvis/spaces/mod.rs"));
    }
    pub mod sessions {
        include!(concat!(env!("OUT_DIR"), "/jarvis/sessions/mod.rs"));
    }
    pub mod events {
        include!(concat!(env!("OUT_DIR"), "/jarvis/events/mod.rs"));
    }
    pub mod issues {
        include!(concat!(env!("OUT_DIR"), "/jarvis/issues/mod.rs"));
    }
    pub mod bots {
        include!(concat!(env!("OUT_DIR"), "/jarvis/bots/mod.rs"));
    }
    pub mod settings {
        include!(concat!(env!("OUT_DIR"), "/jarvis/settings/mod.rs"));
    }
}

pub use jarvis::bots;
pub use jarvis::common;
pub use jarvis::events;
pub use jarvis::issues;
pub use jarvis::sessions;
pub use jarvis::settings;
pub use jarvis::spaces;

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
            "/tmp/jarvis".to_string(),
            common::ServerCapabilities::new(true, true, true, true, true, true),
        );
        let json = serde_json::to_value(&health).expect("serialize health");
        assert_eq!(json["uptimeSecs"], 42);
        assert_eq!(json["dataDir"], "/tmp/jarvis");
        assert_eq!(json["capabilities"]["interactiveBrokers"], true);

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
    }

    #[test]
    fn swift_codegen_succeeds_for_all_jarvis_schemas() {
        use fluorite_codegen::code_gen::fs::RealFileSystem;
        use fluorite_codegen::code_gen::swift::SwiftTemplateGenerator;
        use std::sync::Arc;

        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let api_dir = manifest_dir.join("../../api");
        let out_dir = std::env::temp_dir().join(format!(
            "jarvis-api-swift-codegen-{}",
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

        assert!(out_dir.join("jarvis/common/HealthResponse.swift").exists());
        assert!(out_dir.join("jarvis/events/ServerEvent.swift").exists());
        assert!(out_dir.join("jarvis/spaces/Space.swift").exists());
        assert!(out_dir.join("jarvis/sessions/Session.swift").exists());
        assert!(out_dir.join("jarvis/issues/Issue.swift").exists());
        assert!(out_dir.join("jarvis/bots/Bot.swift").exists());
        assert!(out_dir.join("jarvis/settings/Settings.swift").exists());

        let _ = std::fs::remove_dir_all(&out_dir);
    }
}
