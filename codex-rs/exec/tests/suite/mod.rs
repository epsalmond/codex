// Aggregates all former standalone integration tests as modules.
mod add_dir;
mod agents_md;
mod apply_patch;
mod approval_policy;
mod auth_env;
mod broken_pipe;
#[path = "completion_backfill_tests.rs"]
mod completion_backfill;
#[path = "cyber_access_program_tests.rs"]
mod cyber_access_program;
mod daybreak;
mod ephemeral;
mod hooks;
mod mcp_required_exit;
mod memories;
mod originator;
mod output_last_message;
mod output_schema;
mod prompt_stdin;
mod resume;
mod review;
mod sandbox;
#[cfg(target_os = "macos")]
mod seatbelt;
mod server_error_exit;
mod work_drain;
mod worktree;
