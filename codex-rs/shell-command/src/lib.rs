//! Command parsing and safety utilities shared across Codex crates.

pub mod shell_detect;
pub mod shell_snapshot;
mod startup;

pub use startup::shell_startup_script;

pub mod bash;
pub(crate) mod command_safety;
pub mod idle_delay;
pub mod parse_command;
pub mod powershell;

pub use command_safety::is_dangerous_command;
pub use idle_delay::is_idle_shell_delay;
