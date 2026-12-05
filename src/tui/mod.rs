mod actions_menu;
mod app;
mod backend;
#[cfg(test)]
pub(crate) mod contract_outputs;
mod export;
mod list_change;
#[cfg(test)]
pub(crate) mod output_coverage;
mod runtime;
pub mod search;
mod semantic_worker;
mod supervisor;
pub mod theme;
mod ui;
#[cfg(test)]
mod user_text_coverage;
pub mod viewer;

#[cfg(test)]
pub(crate) use actions_menu::SessionAction;
#[cfg(test)]
pub(crate) use app::claude_home;
pub use app::{Action, DirectFile, ListFilters, ListSearchMode, TuiSearchOptions};
pub(crate) use export::{ExportOptions, plain_text};
pub use runtime::{run_single_file, run_with_loader};
pub(crate) use semantic_worker::MODEL_THREADS;
#[cfg(test)]
pub(crate) use semantic_worker::session_list_candidates;
pub(crate) use ui::format_tokens;
pub use viewer::{RenderOptions, ToolDisplayMode};
