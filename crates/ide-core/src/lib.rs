//! Shared IDE core.
//!
//! Owns the application session: workspace and trust, open documents and
//! their files, configuration and profiles, themes, decorations, commands,
//! and coordination of language services. It depends on `ide-text`,
//! `ide-languages` and `ide-extensions`, and on no GUI toolkit; the desktop
//! app is one client of this API, the benchmark tool another.

mod ai_edit;
mod ai_host;
pub mod ai_tools;
mod background;
pub mod commands;
pub mod config;
pub mod decorations;
pub mod documents;
mod fsio;
pub mod keybindings;
pub mod metrics;
pub mod profile;
mod session;
pub mod theme;
pub mod tickets;
pub mod trust;
pub mod workspace;
mod workspace_fs;

pub use background::{BackgroundLimits, Busy};
pub use session::{
    Authorization, BUNDLED_EXTENSIONS, CloseError, CommandOutcome, Ide, IdeEvent, IdeOptions,
    LanguageStatus, Notice, OpenRequest, OpenWorkspaceError, ProjectsState, SemanticStatus,
};
pub use session::{
    debug, fileops, prediction, recovery, search, semantics, tasks, terminals, transaction,
};

pub use ide_ai as ai;
pub use ide_extensions as extensions;
pub use ide_languages as languages;
pub use ide_text as text;
