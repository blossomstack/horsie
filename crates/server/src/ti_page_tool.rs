use crate::avatar::{MAX_PAGE_ASSET_BYTES, load_and_validate_raster_image_file};
use crate::horsie_message_user_tool::resolve_space_comms_sender;
use crate::space_bot_tools::resolve_space_caller;
use crate::ti_tools::{TiAdminContext, TiStateChange};
use async_trait::async_trait;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use horsie_core::policy::RuleOutcome;
use horsie_core::{
    Extension, ExtensionContext, InboxSeverity, PermissionMode, Result, Tool, ToolCall,
    ToolContext, ToolDefinition, ToolResult, ToolRisk, new_id,
};
use horsie_extensions::{
    CalloutTone, ChoiceKind, ChoiceOption, CommsFeedItemRecord, MetricItem, PageBlock, PageRecord,
    PageSection, PageStatus, PendingPageAsset, SessionStore,
};

pub const TI_PAGE_TOOL_NAME: &str = "horsie_page";
pub const PAGE_PUBLISHED_SOURCE_KIND: &str = "page_published";

fn format_page_published_comms_body(summary: &str, page_id: &str) -> String {
    let lead = summary.trim();
    let lead = if lead.is_empty() {
        "Published a new Page."
    } else {
        lead
    };
    format!("{lead}\n\n[Open Page](horsie://page/{page_id})")
}

const SECTIONS_SCHEMA_HINT: &str = "Expected array of PageSection: \
{ id: string, title: string, blocks: PageBlock[] }. \
Each PageBlock requires 'type' and 'id': \
markdown { type: \"markdown\", id, content } | \
callout { type: \"callout\", id, tone: \"info\"|\"tip\"|\"warning\", title?, content } | \
metrics { type: \"metrics\", id, items: [{ label, value, caption? }] } | \
choice { type: \"choice\", id, title, description?, kind: \"single\"|\"multi\"|\"confirm\"|\"text\", options?: [{ id, label, description?, default? }], allow_note?, required? } | \
image { type: \"image\", id, path? (local PNG/JPEG/WebP <= 5 MiB), asset_url? (existing hosted URL on update), caption?, alt? }.";

#[derive(Debug, Deserialize)]
struct ToolPageSection {
    id: String,
    title: String,
    blocks: Vec<ToolPageBlock>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ToolPageBlock {
    Markdown {
        id: String,
        content: String,
    },
    Callout {
        id: String,
        tone: CalloutTone,
        #[serde(default)]
        title: Option<String>,
        content: String,
    },
    Metrics {
        id: String,
        items: Vec<MetricItem>,
    },
    Choice {
        id: String,
        title: String,
        #[serde(default)]
        description: Option<String>,
        kind: ChoiceKind,
        #[serde(default)]
        options: Vec<ChoiceOption>,
        #[serde(default)]
        allow_note: bool,
        #[serde(default)]
        required: bool,
    },
    Image {
        id: String,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        asset_url: Option<String>,
        #[serde(default)]
        caption: Option<String>,
        #[serde(default)]
        alt: Option<String>,
    },
}

fn trim_non_empty(opt: Option<String>) -> Option<String> {
    opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn extract_existing_page_asset_id<'a>(page_id: &str, asset_url: &'a str) -> Option<&'a str> {
    let prefix = format!("/api/v1/pages/{page_id}/assets/");
    let asset_id = asset_url.strip_prefix(&prefix)?;
    if asset_id.is_empty()
        || asset_id.contains('/')
        || asset_id.contains('?')
        || asset_id.contains('#')
    {
        return None;
    }
    Some(asset_id)
}

fn resolve_sections_and_assets(
    store: &SessionStore,
    page_id: &str,
    allow_existing_asset_url: bool,
    working_dir: &Path,
    raw_sections: Vec<ToolPageSection>,
) -> std::result::Result<(Vec<PageSection>, Vec<PendingPageAsset>), String> {
    let mut sections = Vec::with_capacity(raw_sections.len());
    let mut pending_assets = Vec::new();

    for section in raw_sections {
        let mut blocks = Vec::with_capacity(section.blocks.len());
        for block in section.blocks {
            match block {
                ToolPageBlock::Markdown { id, content } => {
                    blocks.push(PageBlock::Markdown { id, content });
                }
                ToolPageBlock::Callout {
                    id,
                    tone,
                    title,
                    content,
                } => {
                    blocks.push(PageBlock::Callout {
                        id,
                        tone,
                        title,
                        content,
                    });
                }
                ToolPageBlock::Metrics { id, items } => {
                    blocks.push(PageBlock::Metrics { id, items });
                }
                ToolPageBlock::Choice {
                    id,
                    title,
                    description,
                    kind,
                    options,
                    allow_note,
                    required,
                } => {
                    blocks.push(PageBlock::Choice {
                        id,
                        title,
                        description,
                        kind,
                        options,
                        allow_note,
                        required,
                    });
                }
                ToolPageBlock::Image {
                    id,
                    path,
                    asset_url,
                    caption,
                    alt,
                } => {
                    let path = trim_non_empty(path);
                    let asset_url = trim_non_empty(asset_url);
                    let caption = trim_non_empty(caption);
                    let alt = trim_non_empty(alt);

                    if let Some(raw_path) = path {
                        let (mime, bytes, sha256) = load_and_validate_raster_image_file(
                            &raw_path,
                            Some(working_dir),
                            MAX_PAGE_ASSET_BYTES,
                            "path",
                            "page image",
                        )
                        .map_err(|err| format!("image block '{id}': {}", err.message()))?;
                        let asset_id = new_id();
                        let hosted_url = format!("/api/v1/pages/{page_id}/assets/{asset_id}");
                        pending_assets.push(PendingPageAsset {
                            id: asset_id,
                            mime_type: mime.to_string(),
                            bytes,
                            sha256,
                        });
                        blocks.push(PageBlock::Image {
                            id,
                            asset_url: hosted_url,
                            mime_type: Some(mime.to_string()),
                            caption,
                            alt,
                        });
                    } else if let Some(raw_url) = asset_url {
                        if !allow_existing_asset_url {
                            return Err(format!(
                                "image block '{id}' on publish requires 'path' pointing to a local PNG, JPEG, or WebP file"
                            ));
                        }
                        let Some(asset_id) = extract_existing_page_asset_id(page_id, &raw_url)
                        else {
                            return Err(format!(
                                "image block '{id}' has invalid asset_url '{raw_url}': expected '/api/v1/pages/{page_id}/assets/<asset_id>'"
                            ));
                        };
                        let existing_mime = store
                            .get_page_asset_mime(page_id, asset_id)
                            .map_err(|e| e.to_string())?
                            .ok_or_else(|| {
                                format!(
                                    "image block '{id}' references unknown asset '{asset_id}' on page '{page_id}'"
                                )
                            })?;
                        blocks.push(PageBlock::Image {
                            id,
                            asset_url: format!("/api/v1/pages/{page_id}/assets/{asset_id}"),
                            mime_type: Some(existing_mime),
                            caption,
                            alt,
                        });
                    } else {
                        return Err(if allow_existing_asset_url {
                            format!(
                                "image block '{id}' requires either 'path' (local PNG/JPEG/WebP file) or an existing 'asset_url' for this page"
                            )
                        } else {
                            format!(
                                "image block '{id}' requires 'path' pointing to a local PNG, JPEG, or WebP file"
                            )
                        });
                    }
                }
            }
        }
        sections.push(PageSection {
            id: section.id,
            title: section.title,
            blocks,
        });
    }

    Ok((sections, pending_assets))
}

fn invalid_sections_error(err: impl std::fmt::Display) -> String {
    format!("Invalid 'sections' schema: {err}\n{SECTIONS_SCHEMA_HINT}")
}

fn page_block_schema() -> Value {
    let metric_item_schema = json!({
        "type": "object",
        "properties": {
            "label": {
                "type": "string",
                "description": "Metric label."
            },
            "value": {
                "type": "string",
                "description": "Metric value."
            },
            "caption": {
                "type": "string",
                "description": "Optional metric caption."
            }
        },
        "required": ["label", "value"]
    });
    let choice_option_schema = json!({
        "type": "object",
        "properties": {
            "id": {
                "type": "string",
                "description": "Unique option ID within this choice block."
            },
            "label": {
                "type": "string",
                "description": "Non-empty option label."
            },
            "description": {
                "type": "string",
                "description": "Optional option description."
            },
            "default": {
                "type": "boolean",
                "description": "Optional pre-selected flag (default false)."
            }
        },
        "required": ["id", "label"]
    });
    json!({
        "type": "object",
        "properties": {
            "type": {
                "type": "string",
                "enum": ["markdown", "callout", "metrics", "choice", "image"],
                "description": "Block variant."
            },
            "id": {
                "type": "string",
                "description": "Unique block ID within the page."
            },
            "content": {
                "type": "string",
                "description": "Markdown text (required for 'markdown' and 'callout')."
            },
            "tone": {
                "type": "string",
                "enum": ["info", "tip", "warning"],
                "description": "Visual tone (required for 'callout')."
            },
            "title": {
                "type": "string",
                "description": "Optional heading for 'callout'; required question title for 'choice'."
            },
            "description": {
                "type": "string",
                "description": "Optional helper text for 'choice'."
            },
            "items": {
                "type": "array",
                "description": "Key/value metric items (required for 'metrics').",
                "items": metric_item_schema
            },
            "kind": {
                "type": "string",
                "enum": ["single", "multi", "confirm", "text"],
                "description": "Interaction kind (required for 'choice')."
            },
            "options": {
                "type": "array",
                "description": "Selectable options (required for 'choice' with kind 'single' or 'multi').",
                "items": choice_option_schema
            },
            "allow_note": {
                "type": "boolean",
                "description": "Optional flag allowing an extra note field (for 'choice', default false)."
            },
            "required": {
                "type": "boolean",
                "description": "Optional flag marking this choice as required (for 'choice', default false)."
            },
            "path": {
                "type": "string",
                "description": "Local file path to a PNG, JPEG, or WebP image (<= 5 MiB) to host with this page (for 'image')."
            },
            "asset_url": {
                "type": "string",
                "description": "Existing hosted asset URL ('/api/v1/pages/{page_id}/assets/{asset_id}') to preserve an image on 'update' (for 'image')."
            },
            "caption": {
                "type": "string",
                "description": "Optional caption displayed under an 'image' block."
            },
            "alt": {
                "type": "string",
                "description": "Optional accessible alt text for an 'image' block."
            }
        },
        "required": ["type", "id"]
    })
}

fn page_sections_schema() -> Value {
    json!({
        "type": "array",
        "description": "Ordered array of PageSection objects ({ id, title, blocks }). Required for publish and update.",
        "items": {
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "Unique section ID within the page."
                },
                "title": {
                    "type": "string",
                    "description": "Non-empty section heading."
                },
                "blocks": {
                    "type": "array",
                    "description": "Ordered list of content blocks in this section.",
                    "items": page_block_schema()
                }
            },
            "required": ["id", "title", "blocks"]
        }
    })
}

/// Resolves the authorized `space_id` for a `ti_page` call from `session_id`.
///
/// Space Maintainers, the built-in Horsie root bot (root space maintainer), and coding sessions in any
/// space are allowed and strictly scoped to their own `space_id`. Legacy non-maintainer bots and
/// orphan sessions outside any space are blocked.
pub(crate) fn resolve_ti_page_space(
    store: &SessionStore,
    session_id: &str,
) -> std::result::Result<String, String> {
    if let Some(caller) = resolve_space_caller(store, session_id) {
        return Ok(caller.space_id().to_string());
    }
    Err(
        "Tool `ti_page` is only available to Space Maintainers, the built-in Horsie root bot, and coding sessions belonging to a space."
            .to_string(),
    )
}

fn compact_page_json(page: &PageRecord) -> Value {
    json!({
        "page_id": page.id,
        "space_id": page.space_id,
        "session_id": page.session_id,
        "title": page.title,
        "summary": page.summary,
        "status": page.status.as_str(),
        "version": page.version,
        "section_count": page.section_count(),
        "choice_count": page.choice_count(),
        "answered_count": page.answered_count(),
        "link": format!("horsie://page/{}", page.id),
    })
}

pub struct TiPageTool {
    admin: Arc<TiAdminContext>,
}

impl TiPageTool {
    pub fn new(admin: Arc<TiAdminContext>) -> Self {
        Self { admin }
    }
}

#[async_trait]
impl Tool for TiPageTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: TI_PAGE_TOOL_NAME.to_string(),
            description: "Publish, update, inspect, list, or archive structured multi-section **Pages** \
                with native blocks (`markdown`, `callout`, `metrics`, `choice`, `image`) stored in Horsie's database \
                instead of dumping long walls of markdown in chat. Strictly scoped to the caller's own space."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["publish", "update", "get", "list", "archive"],
                        "description": "Operation to perform."
                    },
                    "page_id": {
                        "type": "string",
                        "description": "Target page ID (required for update, get, archive)."
                    },
                    "title": {
                        "type": "string",
                        "description": "Non-empty page title (required for publish and update)."
                    },
                    "summary": {
                        "type": "string",
                        "description": "Optional short summary displayed in page lists and cards."
                    },
                    "sections": page_sections_schema(),
                    "reset_responses": {
                        "type": "boolean",
                        "description": "For 'update': if true, clear all existing user responses instead of preserving surviving choice block IDs (default false)."
                    },
                    "session_id": {
                        "type": "string",
                        "description": "Optional session_id filter for 'list'."
                    },
                    "status": {
                        "type": "string",
                        "enum": ["open", "submitted", "archived"],
                        "description": "Optional status filter for 'list'."
                    }
                },
                "required": ["action"]
            }),
        }
    }

    fn risk(&self) -> ToolRisk {
        ToolRisk::Mutating
    }

    fn permission_rule(&self, _mode: PermissionMode, call: &ToolCall) -> Option<RuleOutcome> {
        let action = call
            .arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        match action {
            "publish" | "update" | "get" | "list" | "archive" => Some(RuleOutcome::Allow(
                "Space-isolated ti_page action auto-approved".to_string(),
            )),
            _ => None,
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(action) = call.arguments.get("action").and_then(|v| v.as_str()) else {
            return Ok(ToolResult::error(
                &call.id,
                &call.name,
                "Missing required argument 'action'. Must be one of: publish, update, get, list, archive.",
            ));
        };

        let space_id = match resolve_ti_page_space(&self.admin.store, &ctx.session_id) {
            Ok(id) => id,
            Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
        };

        match action {
            "publish" => {
                let Some(title) = call.arguments.get("title").and_then(|v| v.as_str()) else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'title' for action 'publish'.",
                    ));
                };
                let summary = call
                    .arguments
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let Some(raw_sections) = call.arguments.get("sections") else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'sections' for action 'publish'.",
                    ));
                };
                let raw_sections: Vec<ToolPageSection> =
                    match serde_json::from_value(raw_sections.clone()) {
                        Ok(s) => s,
                        Err(e) => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                invalid_sections_error(e),
                            ));
                        }
                    };
                let page_id = new_id();
                let (sections, pending_assets) = match resolve_sections_and_assets(
                    &self.admin.store,
                    &page_id,
                    false,
                    &ctx.working_dir,
                    raw_sections,
                ) {
                    Ok(res) => res,
                    Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
                };
                let page = match self.admin.store.create_page_with_id_and_assets(
                    &page_id,
                    &space_id,
                    &ctx.session_id,
                    title,
                    summary,
                    sections,
                    pending_assets,
                ) {
                    Ok(p) => p,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };
                self.admin.emit(TiStateChange::PagesUpdated {
                    space_id: page.space_id.clone(),
                    page_id: Some(page.id.clone()),
                });
                let (space_name, sender_icon) =
                    resolve_space_comms_sender(&self.admin.store, &page.space_id);
                let comms_record = CommsFeedItemRecord {
                    id: new_id(),
                    source_kind: PAGE_PUBLISHED_SOURCE_KIND.to_string(),
                    created_at: Utc::now().to_rfc3339(),
                    sender_type: "bot".to_string(),
                    sender_name: space_name.clone(),
                    sender_icon,
                    sender_space_id: Some(page.space_id.clone()),
                    sender_space_name: Some(space_name),
                    recipient_alias: "@You".to_string(),
                    recipient_space_id: None,
                    recipient_space_name: None,
                    recipient_session_id: Some(page.session_id.clone()),
                    recipient_session_title: None,
                    subject: Some(page.title.clone()),
                    body: format_page_published_comms_body(&page.summary, &page.id),
                    kind: None,
                    thread_id: None,
                    hop_count: None,
                    attachments: Vec::new(),
                    routed_by: None,
                };
                if let Err(err) = self.admin.store.insert_comms_feed_item(&comms_record) {
                    tracing::warn!(
                        page_id = %page.id,
                        space_id = %page.space_id,
                        error = %err,
                        "failed to persist published page comms feed item"
                    );
                } else {
                    self.admin.emit(TiStateChange::BotMessageUserCreated {
                        item: comms_record,
                        severity: InboxSeverity::Info,
                    });
                }
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&compact_page_json(&page))
                        .unwrap_or_else(|_| "{}".to_string()),
                ))
            }
            "update" => {
                let Some(page_id) = call
                    .arguments
                    .get("page_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'page_id' for action 'update'.",
                    ));
                };
                let Some(title) = call.arguments.get("title").and_then(|v| v.as_str()) else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'title' for action 'update'.",
                    ));
                };
                let summary = call
                    .arguments
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let Some(raw_sections) = call.arguments.get("sections") else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'sections' for action 'update'.",
                    ));
                };
                let raw_sections: Vec<ToolPageSection> =
                    match serde_json::from_value(raw_sections.clone()) {
                        Ok(s) => s,
                        Err(e) => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                invalid_sections_error(e),
                            ));
                        }
                    };
                match self.admin.store.get_page(page_id) {
                    Ok(Some(existing)) if existing.space_id == space_id => {}
                    Ok(_) => {
                        return Ok(ToolResult::error(
                            &call.id,
                            &call.name,
                            format!("Page '{page_id}' not found."),
                        ));
                    }
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                }
                let (sections, new_assets) = match resolve_sections_and_assets(
                    &self.admin.store,
                    page_id,
                    true,
                    &ctx.working_dir,
                    raw_sections,
                ) {
                    Ok(res) => res,
                    Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
                };
                let reset_responses = call
                    .arguments
                    .get("reset_responses")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let page = match self.admin.store.update_page_with_assets(
                    page_id,
                    Some(&space_id),
                    title,
                    summary,
                    sections,
                    reset_responses,
                    new_assets,
                ) {
                    Ok(p) => p,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };
                self.admin.emit(TiStateChange::PagesUpdated {
                    space_id: page.space_id.clone(),
                    page_id: Some(page.id.clone()),
                });
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&compact_page_json(&page))
                        .unwrap_or_else(|_| "{}".to_string()),
                ))
            }
            "get" => {
                let Some(page_id) = call
                    .arguments
                    .get("page_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'page_id' for action 'get'.",
                    ));
                };
                match self.admin.store.get_page(page_id) {
                    Ok(Some(page)) if page.space_id == space_id => Ok(ToolResult::text(
                        &call.id,
                        &call.name,
                        serde_json::to_string_pretty(&page).unwrap_or_else(|_| "{}".to_string()),
                    )),
                    Ok(_) => Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        format!("Page '{page_id}' not found in this space."),
                    )),
                    Err(e) => Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                }
            }
            "list" => {
                let session_filter = call
                    .arguments
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let status_filter = match call
                    .arguments
                    .get("status")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    None => None,
                    Some(raw) => match PageStatus::parse(raw) {
                        Some(st) => Some(st),
                        None => {
                            return Ok(ToolResult::error(
                                &call.id,
                                &call.name,
                                format!(
                                    "Invalid 'status' '{raw}': must be 'open', 'submitted', or 'archived'."
                                ),
                            ));
                        }
                    },
                };
                match self
                    .admin
                    .store
                    .list_pages(&space_id, session_filter, status_filter)
                {
                    Ok(pages) => Ok(ToolResult::text(
                        &call.id,
                        &call.name,
                        serde_json::to_string_pretty(&json!({ "pages": pages }))
                            .unwrap_or_else(|_| "{}".to_string()),
                    )),
                    Err(e) => Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                }
            }
            "archive" => {
                let Some(page_id) = call
                    .arguments
                    .get("page_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolResult::error(
                        &call.id,
                        &call.name,
                        "Missing required argument 'page_id' for action 'archive'.",
                    ));
                };
                let page = match self.admin.store.archive_page(page_id, Some(&space_id)) {
                    Ok(p) => p,
                    Err(e) => return Ok(ToolResult::error(&call.id, &call.name, e.to_string())),
                };
                self.admin.emit(TiStateChange::PagesUpdated {
                    space_id: page.space_id.clone(),
                    page_id: Some(page.id.clone()),
                });
                Ok(ToolResult::text(
                    &call.id,
                    &call.name,
                    serde_json::to_string_pretty(&compact_page_json(&page))
                        .unwrap_or_else(|_| "{}".to_string()),
                ))
            }
            other => Ok(ToolResult::error(
                &call.id,
                &call.name,
                format!(
                    "Invalid action '{other}'. Must be one of: publish, update, get, list, archive."
                ),
            )),
        }
    }
}

pub struct TiPageExtension {
    admin: Arc<TiAdminContext>,
}

impl TiPageExtension {
    pub fn new(admin: Arc<TiAdminContext>) -> Self {
        Self { admin }
    }
}

impl Extension for TiPageExtension {
    fn id(&self) -> &str {
        "ti.extension.ti_page"
    }

    fn name(&self) -> &str {
        "Horsie Page Tool"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_tool(Arc::new(TiPageTool::new(self.admin.clone())));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space_bot_tools::SpaceBotExtension;
    use crate::ti_tools::TiAdminExtension;
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use horsie_core::{
        ExtensionHost, HookAction, ProviderRegistry, QuestionBroker, ThinkingLevel, ToolRegistry,
    };
    use horsie_extensions::{BUILTIN_TI_SESSION_ID, prepare_bridge_context};
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ti-page-tool-{name}-{}", horsie_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn tool_ctx(session_id: &str, working_dir: PathBuf) -> ToolContext {
        let (events, _) = broadcast::channel(16);
        ToolContext {
            session_id: session_id.to_string(),
            working_dir,
            cancel: CancellationToken::new(),
            question_broker: QuestionBroker::new(),
            events,
            subagent_executor: None,
        }
    }

    fn call(args: Value) -> ToolCall {
        ToolCall {
            id: horsie_core::new_id(),
            name: TI_PAGE_TOOL_NAME.to_string(),
            arguments: args,
            provider_meta: Default::default(),
        }
    }

    fn result_text(res: &ToolResult) -> String {
        res.content
            .iter()
            .filter_map(|b| match b {
                horsie_core::ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn ti_page_admin_gate_space_gate_and_bridge_matrix() {
        let dir = temp_dir("matrix");
        let store = SessionStore::open(&dir).unwrap();
        let _root_bot = store.ensure_builtin_ti_bot(ThinkingLevel::Medium).unwrap();
        let space_a = store.create_space("SpaceA").unwrap();
        let space_b = store.create_space("SpaceB").unwrap();
        let bot_a = store
            .ensure_space_bot(&space_a.id, ThinkingLevel::Medium)
            .unwrap();
        let coding_a = store
            .create_session_in_space(&space_a.id, Some("Coder A".into()), "demo", "m")
            .unwrap();
        let coding_b = store
            .create_session_in_space(&space_b.id, Some("Coder B".into()), "demo", "m")
            .unwrap();
        let orphan_sid = "orphan-non-space-session";

        let (tx, _rx) = broadcast::channel(16);
        let settings = crate::settings::SettingsService::load(
            store.clone(),
            ProviderRegistry::new(),
            tx.clone(),
        );
        let admin = TiAdminContext::new(store.clone(), settings, tx);
        let host = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
        host.register_extension(Arc::new(TiAdminExtension::new(admin.clone())))
            .unwrap();
        host.register_extension(Arc::new(SpaceBotExtension::new(admin.clone())))
            .unwrap();
        host.register_extension(Arc::new(TiPageExtension::new(admin.clone())))
            .unwrap();

        let bridge_tool_names = |sid: &str| {
            let host = &host;
            let sid = sid.to_string();
            async move {
                let prepared = prepare_bridge_context(host, &sid, None, None)
                    .await
                    .unwrap();
                prepared
                    .bridge_tools
                    .into_iter()
                    .map(|t| t.definition().name)
                    .collect::<BTreeSet<_>>()
            }
        };

        let hooks = host.hooks();
        let check_call = |sid: &str, name: &str, args: Value| {
            let hooks = hooks.clone();
            let sid = sid.to_string();
            let name = name.to_string();
            async move {
                let mut c = ToolCall {
                    id: horsie_core::new_id(),
                    name,
                    arguments: args,
                    provider_meta: Default::default(),
                };
                for h in hooks {
                    if let HookAction::Block(reason) =
                        h.before_tool_call(&sid, &mut c).await.unwrap()
                    {
                        return Err(reason);
                    }
                }
                Ok(())
            }
        };

        // 1. Visibility in prepare_bridge_context
        assert!(bridge_tool_names(BUILTIN_TI_SESSION_ID).await.contains(TI_PAGE_TOOL_NAME));
        assert!(bridge_tool_names(&bot_a.session_id).await.contains(TI_PAGE_TOOL_NAME));
        assert!(bridge_tool_names(&coding_a.id).await.contains(TI_PAGE_TOOL_NAME));
        assert!(!bridge_tool_names(orphan_sid).await.contains(TI_PAGE_TOOL_NAME));

        // 2. Gate checks: Horsie root bot, maintainer, coding allowed; orphan blocked
        assert!(check_call(BUILTIN_TI_SESSION_ID, TI_PAGE_TOOL_NAME, json!({ "action": "list" })).await.is_ok());
        assert!(check_call(&bot_a.session_id, TI_PAGE_TOOL_NAME, json!({ "action": "list" })).await.is_ok());
        assert!(check_call(&coding_a.id, TI_PAGE_TOOL_NAME, json!({ "action": "list" })).await.is_ok());
        assert!(check_call(orphan_sid, TI_PAGE_TOOL_NAME, json!({ "action": "list" })).await.is_err());

        // 3. Execute-time CRUD & cross-space isolation
        let tool = TiPageTool::new(admin);
        let ctx_a = tool_ctx(&coding_a.id, space_a.workspace_dir.clone());
        let ctx_b = tool_ctx(&coding_b.id, space_b.workspace_dir.clone());
        let ctx_orphan = tool_ctx(orphan_sid, dir.clone());

        let sections = json!([{
            "id": "s1",
            "title": "Overview",
            "blocks": [
                { "type": "markdown", "id": "b1", "content": "Details" },
                {
                    "type": "choice",
                    "id": "c1",
                    "title": "Proceed?",
                    "kind": "confirm"
                }
            ]
        }]);

        let pub_res = tool
            .execute(
                &call(json!({
                    "action": "publish",
                    "title": "Brief A",
                    "summary": "Short summary",
                    "sections": sections
                })),
                &ctx_a,
            )
            .await
            .unwrap();
        assert!(!pub_res.is_error, "publish failed: {}", result_text(&pub_res));
        let pub_json: Value = serde_json::from_str(&result_text(&pub_res)).unwrap();
        let page_id = pub_json["page_id"].as_str().unwrap().to_string();
        assert_eq!(pub_json["link"], format!("horsie://page/{page_id}"));
        assert_eq!(pub_json["choice_count"], 1);
        assert_eq!(pub_json["answered_count"], 0);

        // Space B cannot get, update, or archive Space A's page
        let cross_get = tool
            .execute(&call(json!({ "action": "get", "page_id": page_id })), &ctx_b)
            .await
            .unwrap();
        assert!(cross_get.is_error);
        let cross_archive = tool
            .execute(&call(json!({ "action": "archive", "page_id": page_id })), &ctx_b)
            .await
            .unwrap();
        assert!(cross_archive.is_error);

        // Orphan session rejected at execute time
        let orphan_res = tool
            .execute(&call(json!({ "action": "list" })), &ctx_orphan)
            .await
            .unwrap();
        assert!(orphan_res.is_error);

        // Space A maintainer CAN read & archive Space A's page
        let ctx_bot_a = tool_ctx(&bot_a.session_id, space_a.workspace_dir.clone());
        let bot_get = tool
            .execute(&call(json!({ "action": "get", "page_id": page_id })), &ctx_bot_a)
            .await
            .unwrap();
        assert!(!bot_get.is_error);
        let arch = tool
            .execute(&call(json!({ "action": "archive", "page_id": page_id })), &ctx_bot_a)
            .await
            .unwrap();
        assert!(!arch.is_error);

        // Permission rule auto-allows valid actions
        let c = call(json!({ "action": "publish" }));
        assert!(matches!(
            tool.permission_rule(PermissionMode::Ask, &c),
            Some(RuleOutcome::Allow(_))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn assert_no_unsupported_schema_keywords(value: &Value, path: &str) {
        const FORBIDDEN: &[&str] = &["oneOf", "anyOf", "allOf", "$ref", "$defs"];
        match value {
            Value::Object(map) => {
                for (k, v) in map {
                    assert!(
                        !FORBIDDEN.contains(&k.as_str()),
                        "found unsupported schema keyword '{k}' at {path}"
                    );
                    assert_no_unsupported_schema_keywords(v, &format!("{path}.{k}"));
                }
            }
            Value::Array(arr) => {
                for (idx, v) in arr.iter().enumerate() {
                    assert_no_unsupported_schema_keywords(v, &format!("{path}[{idx}]"));
                }
            }
            _ => {}
        }
    }

    #[test]
    fn ti_page_definition_exposes_full_provider_safe_sections_schema() {
        let dir = temp_dir("schema");
        let store = SessionStore::open(&dir).unwrap();
        let (tx, _rx) = broadcast::channel(16);
        let settings = crate::settings::SettingsService::load(
            store.clone(),
            ProviderRegistry::new(),
            tx.clone(),
        );
        let admin = TiAdminContext::new(store, settings, tx);
        let def = TiPageTool::new(admin).definition();

        // Round-trip through JSON as MCP tools/list does.
        let mcp_wire = serde_json::to_string(&json!({
            "name": def.name,
            "description": def.description,
            "inputSchema": def.input_schema,
        }))
        .unwrap();
        let round_tripped: Value = serde_json::from_str(&mcp_wire).unwrap();
        let schema = &round_tripped["inputSchema"];
        assert_eq!(schema, &def.input_schema);

        assert_no_unsupported_schema_keywords(schema, "input_schema");

        let section_item = &schema["properties"]["sections"]["items"];
        assert_eq!(section_item["required"], json!(["id", "title", "blocks"]));
        let section_props = section_item["properties"].as_object().unwrap();
        assert!(section_props.contains_key("id"));
        assert!(section_props.contains_key("title"));
        assert!(section_props.contains_key("blocks"));

        let block_item = &section_props["blocks"]["items"];
        assert_eq!(block_item["required"], json!(["type", "id"]));
        let block_props = block_item["properties"].as_object().unwrap();
        for key in [
            "type",
            "id",
            "content",
            "tone",
            "title",
            "description",
            "items",
            "kind",
            "options",
            "allow_note",
            "required",
            "path",
            "asset_url",
            "caption",
            "alt",
        ] {
            assert!(block_props.contains_key(key), "missing block prop '{key}'");
        }
        assert_eq!(
            block_props["type"]["enum"],
            json!(["markdown", "callout", "metrics", "choice", "image"])
        );
        assert_eq!(
            block_props["tone"]["enum"],
            json!(["info", "tip", "warning"])
        );
        assert_eq!(
            block_props["kind"]["enum"],
            json!(["single", "multi", "confirm", "text"])
        );
        assert_eq!(
            block_props["items"]["items"]["required"],
            json!(["label", "value"])
        );
        assert!(block_props["items"]["items"]["properties"]["caption"].is_object());
        assert_eq!(
            block_props["options"]["items"]["required"],
            json!(["id", "label"])
        );
        assert!(block_props["options"]["items"]["properties"]["description"].is_object());
        assert!(block_props["options"]["items"]["properties"]["default"].is_object());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ti_page_invalid_sections_return_actionable_hint() {
        let dir = temp_dir("invalid-sections");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("SchemaSpace").unwrap();
        let coding = store
            .create_session_in_space(&space.id, Some("Coder".into()), "demo", "m")
            .unwrap();
        let (tx, _rx) = broadcast::channel(16);
        let settings = crate::settings::SettingsService::load(
            store.clone(),
            ProviderRegistry::new(),
            tx.clone(),
        );
        let admin = TiAdminContext::new(store, settings, tx);
        let tool = TiPageTool::new(admin);
        let ctx = tool_ctx(&coding.id, space.workspace_dir);

        let bad_sections = json!([{
            "id": "s1",
            "title": "Overview",
            "blocks": [{ "id": "b1", "content": "missing type field" }]
        }]);

        let pub_err = tool
            .execute(
                &call(json!({
                    "action": "publish",
                    "title": "Bad Page",
                    "sections": bad_sections
                })),
                &ctx,
            )
            .await
            .unwrap();
        assert!(pub_err.is_error);
        let pub_msg = result_text(&pub_err);
        assert!(pub_msg.contains("Invalid 'sections' schema:"), "{pub_msg}");
        for expected in ["PageSection", "markdown", "callout", "metrics", "choice"] {
            assert!(
                pub_msg.contains(expected),
                "publish error hint missing '{expected}': {pub_msg}"
            );
        }

        let upd_err = tool
            .execute(
                &call(json!({
                    "action": "update",
                    "page_id": "nonexistent-id",
                    "title": "Bad Update",
                    "sections": bad_sections
                })),
                &ctx,
            )
            .await
            .unwrap();
        assert!(upd_err.is_error);
        let upd_msg = result_text(&upd_err);
        assert!(upd_msg.contains("Invalid 'sections' schema:"), "{upd_msg}");
        for expected in ["PageSection", "markdown", "callout", "metrics", "choice"] {
            assert!(
                upd_msg.contains(expected),
                "update error hint missing '{expected}': {upd_msg}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ti_page_image_publish_validation_and_update_preserve() {
        let dir = temp_dir("image-blocks");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("ImageSpace").unwrap();
        let coding = store
            .create_session_in_space(&space.id, Some("Designer".into()), "demo", "m")
            .unwrap();
        let (tx, _rx) = broadcast::channel(16);
        let settings = crate::settings::SettingsService::load(
            store.clone(),
            ProviderRegistry::new(),
            tx.clone(),
        );
        let admin = TiAdminContext::new(store.clone(), settings, tx);
        let tool = TiPageTool::new(admin);
        let ctx = tool_ctx(&coding.id, space.workspace_dir.clone());

        // Write valid PNG and JPEG fixtures (even with misleading extensions to prove magic-byte sniffing)
        let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01";
        let jpeg_bytes = b"\xFF\xD8\xFF\xE0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00";
        let png_path = dir.join("concept-a.png");
        let jpeg_path = dir.join("concept-b.jpg");
        std::fs::write(&png_path, png_bytes).unwrap();
        std::fs::write(&jpeg_path, jpeg_bytes).unwrap();

        // 1. Publish page with PNG image block -> stores asset, strips local path
        let pub_res = tool
            .execute(
                &call(json!({
                    "action": "publish",
                    "title": "Icon Concepts",
                    "summary": "Review icon options",
                    "sections": [{
                        "id": "s1",
                        "title": "Concepts",
                        "blocks": [{
                            "type": "image",
                            "id": "img-1",
                            "path": png_path.to_string_lossy(),
                            "caption": "Concept A",
                            "alt": "Minimalist icon"
                        }]
                    }]
                })),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!pub_res.is_error, "publish failed: {}", result_text(&pub_res));
        let pub_json: Value = serde_json::from_str(&result_text(&pub_res)).unwrap();
        let page_id = pub_json["page_id"].as_str().unwrap().to_string();

        let stored_page = store.get_page(&page_id).unwrap().expect("page exists");
        let serialized_page = serde_json::to_string(&stored_page).unwrap();
        assert!(
            !serialized_page.contains(&png_path.to_string_lossy().to_string()),
            "local filesystem path must never be persisted: {serialized_page}"
        );
        let (asset_url, asset_id) = match &stored_page.sections[0].blocks[0] {
            PageBlock::Image {
                id,
                asset_url,
                mime_type,
                caption,
                alt,
            } => {
                assert_eq!(id, "img-1");
                assert_eq!(mime_type.as_deref(), Some("image/png"));
                assert_eq!(caption.as_deref(), Some("Concept A"));
                assert_eq!(alt.as_deref(), Some("Minimalist icon"));
                let prefix = format!("/api/v1/pages/{page_id}/assets/");
                let aid = asset_url
                    .strip_prefix(&prefix)
                    .expect("asset_url must match /api/v1/pages/{page_id}/assets/{asset_id}")
                    .to_string();
                (asset_url.clone(), aid)
            }
            other => panic!("expected Image block, got {other:?}"),
        };
        let asset = store
            .get_page_asset(&page_id, &asset_id)
            .unwrap()
            .expect("asset persisted in SQLite");
        assert_eq!(asset.mime_type, "image/png");
        assert_eq!(asset.bytes, png_bytes);
        assert_eq!(asset.sha256.len(), 64);

        // 2. Reject SVG, HTML, >5 MiB, and missing file
        let svg_path = dir.join("evil.svg");
        std::fs::write(&svg_path, b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>").unwrap();
        let html_path = dir.join("fake.png");
        std::fs::write(&html_path, b"<html><body>not a png</body></html>").unwrap();
        let big_path = dir.join("huge.png");
        let mut big_bytes = vec![0u8; MAX_PAGE_ASSET_BYTES + 1];
        big_bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        std::fs::write(&big_path, &big_bytes).unwrap();
        let missing_path = dir.join("does-not-exist.png");

        for (label, bad_path) in [
            ("svg", &svg_path),
            ("html", &html_path),
            ("oversized", &big_path),
            ("missing", &missing_path),
        ] {
            let err_res = tool
                .execute(
                    &call(json!({
                        "action": "publish",
                        "title": format!("Bad {label}"),
                        "sections": [{
                            "id": "s1",
                            "title": "Bad",
                            "blocks": [{
                                "type": "image",
                                "id": "img-bad",
                                "path": bad_path.to_string_lossy()
                            }]
                        }]
                    })),
                    &ctx,
                )
                .await
                .unwrap();
            assert!(
                err_res.is_error,
                "{label} image must be rejected, got: {}",
                result_text(&err_res)
            );
        }

        // 3. Update preserving existing asset_url + adding a second JPEG image
        let upd_res = tool
            .execute(
                &call(json!({
                    "action": "update",
                    "page_id": page_id,
                    "title": "Icon Concepts v2",
                    "summary": "Added concept B",
                    "sections": [{
                        "id": "s1",
                        "title": "Concepts",
                        "blocks": [
                            {
                                "type": "image",
                                "id": "img-1",
                                "asset_url": asset_url,
                                "caption": "Concept A (kept)"
                            },
                            {
                                "type": "image",
                                "id": "img-2",
                                "path": jpeg_path.to_string_lossy(),
                                "caption": "Concept B"
                            }
                        ]
                    }]
                })),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!upd_res.is_error, "update failed: {}", result_text(&upd_res));
        let updated = store.get_page(&page_id).unwrap().unwrap();
        assert_eq!(updated.version, 2);
        assert_eq!(updated.sections[0].blocks.len(), 2);
        match &updated.sections[0].blocks[0] {
            PageBlock::Image {
                asset_url: kept_url,
                mime_type,
                caption,
                ..
            } => {
                assert_eq!(kept_url, &asset_url);
                assert_eq!(mime_type.as_deref(), Some("image/png"));
                assert_eq!(caption.as_deref(), Some("Concept A (kept)"));
            }
            other => panic!("expected kept Image block, got {other:?}"),
        }
        match &updated.sections[0].blocks[1] {
            PageBlock::Image {
                asset_url: second_url,
                mime_type,
                ..
            } => {
                assert_eq!(mime_type.as_deref(), Some("image/jpeg"));
                let aid2 = second_url
                    .strip_prefix(&format!("/api/v1/pages/{page_id}/assets/"))
                    .expect("second asset url");
                let asset2 = store.get_page_asset(&page_id, aid2).unwrap().unwrap();
                assert_eq!(asset2.bytes, jpeg_bytes);
            }
            other => panic!("expected second Image block, got {other:?}"),
        }

        // 4. Reject unknown / cross-page asset_url on update
        let bad_upd = tool
            .execute(
                &call(json!({
                    "action": "update",
                    "page_id": page_id,
                    "title": "Icon Concepts v3",
                    "sections": [{
                        "id": "s1",
                        "title": "Concepts",
                        "blocks": [{
                            "type": "image",
                            "id": "img-x",
                            "asset_url": format!("/api/v1/pages/other-page/assets/{asset_id}")
                        }]
                    }]
                })),
                &ctx,
            )
            .await
            .unwrap();
        assert!(bad_upd.is_error, "cross-page asset_url must be rejected");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
