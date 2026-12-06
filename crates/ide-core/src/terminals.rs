//! Interactive terminals the user opens in the workspace.
//!
//! A terminal runs the user's shell in the workspace folder. It is opened
//! only on request, needs workspace execution trust, and is closed when
//! trust is revoked, another folder opens or the IDE exits. The terminal
//! itself (pseudo-terminal, emulator, bounds) is `ide-terminal`.

use std::fmt;

pub use ide_terminal::{
    ScreenSnapshot, TermKey, Terminal, TerminalError, TerminalExit, TerminalLimits, TerminalSpec,
    key_bytes,
};

use super::Ide;
use crate::trust::Permission;

/// Terminals open at once.
pub const MAX_TERMINALS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TerminalId(pub u64);

#[derive(Default)]
pub(crate) struct TerminalState {
    open: Vec<(TerminalId, String, Terminal)>,
    next: u64,
}

impl fmt::Debug for TerminalState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TerminalState")
            .field("open", &self.open.len())
            .finish()
    }
}

impl Ide {
    /// Open a terminal running the user's shell in the workspace folder.
    pub fn open_terminal(&mut self, rows: u16, cols: u16) -> Result<TerminalId, String> {
        let root = self
            .workspace()
            .map(|w| w.root().to_path_buf())
            .ok_or("no workspace is open")?;
        // A shell at the root can reach every folder below it.
        let authorization = self.authorize_scope(Permission::WorkspaceExecution, &root)?;
        if self.terminals.open.len() >= MAX_TERMINALS {
            return Err(format!("at most {MAX_TERMINALS} terminals can be open"));
        }
        let mut spec = TerminalSpec::shell(&authorization.root);
        spec.rows = rows;
        spec.cols = cols;
        let terminal =
            Terminal::spawn(spec, std::sync::Arc::clone(&self.waker)).map_err(|e| e.to_string())?;
        self.terminals.next += 1;
        let id = TerminalId(self.terminals.next);
        let name = format!(
            "{} {}",
            std::path::Path::new(terminal.program())
                .file_stem()
                .map_or_else(|| "shell".into(), |s| s.to_string_lossy().into_owned()),
            self.terminals.next
        );
        self.terminals.open.push((id, name, terminal));
        Ok(id)
    }

    /// Open terminals: id and display name.
    pub fn terminals(&self) -> Vec<(TerminalId, String)> {
        self.terminals
            .open
            .iter()
            .map(|(id, name, _)| (*id, name.clone()))
            .collect()
    }

    pub fn terminal(&self, id: TerminalId) -> Option<&Terminal> {
        self.terminals
            .open
            .iter()
            .find(|(t, ..)| *t == id)
            .map(|(.., term)| term)
    }

    /// Close a terminal, killing its program.
    pub fn close_terminal(&mut self, id: TerminalId) {
        self.terminals.open.retain(|(t, ..)| *t != id);
    }

    pub(crate) fn close_all_terminals(&mut self) {
        self.terminals.open.clear();
    }
}
