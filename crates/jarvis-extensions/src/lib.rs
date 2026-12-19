pub mod background_jobs;
pub mod computer_control;
pub mod core_tools;
pub mod metrics_store;
pub mod project_context;
pub mod scheduler;
pub mod session_store;
pub mod skills;

pub use background_jobs::{BackgroundJobManager, JobSnapshot, JobStatus, JobSummary};
pub use computer_control::{
    ComputerControlAction, ComputerControlExtension, ComputerControlPermissions,
    ComputerControlTool, DisplayInfo, EnableComputerControlOutcome, ImageOutputFormat,
    KeyModifiers, MACOS_ACCESSIBILITY_SETTINGS_URL, MACOS_SCREEN_RECORDING_SETTINGS_URL,
    MAX_RETAINED_SCREENSHOTS, ParsedKeyCombo, PermissionPromptRequest, PostActionScreenshot,
    TextSegment, WindowBounds, WindowInfo, check_computer_control_permissions,
    enable_space_computer_control, enable_space_computer_control_with_checker, is_app_allowed,
    macos_virtual_keycode, match_window, open_macos_privacy_settings, parse_action,
    parse_image_dimensions, parse_jpeg_dimensions, parse_key_combo, parse_png_dimensions,
    prune_old_computer_control_screenshots, request_computer_control_permissions,
    resolve_coordinates, split_text_for_typing,
};
pub use core_tools::CoreToolsExtension;
pub use metrics_store::{
    BackfillReport, CostEstimator, MetricsExtension, SqliteMetricsStore,
    backfill_metrics_from_session_store,
};
pub use project_context::{
    ProjectContextExtension, load_agent_markdown, load_agent_markdown_with_data_dir,
};
pub use scheduler::{CronExpr, ScheduleExtension, ScheduleKind, ScheduledTask};
pub use session_store::{
    BOT_MEMORY_INDEX_FILENAME, BUILTIN_JARVIS_BOT_ID, BUILTIN_JARVIS_SESSION_ID, DEFAULT_SPACE_ID,
    ROOT_SPACE_ID, SPACE_MEMORY_INDEX_FILENAME, SessionStore, SessionStoreExtension, is_space_bot,
    space_bot_id, space_bot_session_id,
};
pub use skills::{
    DiscoveredSkill, SKILL_FILENAME, SkillFrontmatter, SkillSource, build_available_skills_prompt,
    discover_bot_session_skills, discover_coding_session_skills, discover_project_skills,
    discover_skills_in_plugins_dir, parse_skill_frontmatter,
};
