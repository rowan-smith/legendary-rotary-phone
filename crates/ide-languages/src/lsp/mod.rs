//! Language Server Protocol integration.
//!
//! [`client`] owns one server process and its JSON-RPC transport.
//! [`manager`] decides *when* servers run: lazily, shared per workspace and
//! server, released after an idle grace period, restarted after crashes.

mod client;
pub mod inbox;
mod manager;
pub mod semantic;
mod uri;

use std::path::PathBuf;

pub use client::{ClientError, LspClient, PendingKind, TransportEvent, TransportLimits};
pub use inbox::{InboundBudget, Terminal};
pub use manager::{
    LanguageServiceManager, ManagerEvent, ResourcePolicy, ServiceError, ServiceKey, ServiceState,
    ServiceStatus,
};
pub use uri::{normalize_uri, path_to_uri, uri_to_path};

pub use lsp_types;

/// How to launch a language server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    /// Stable id, e.g. `rust-analyzer`. One server instance runs per
    /// workspace root and id.
    pub id: String,
    pub command: PathBuf,
    pub args: Vec<String>,
    /// Answers to the server's `workspace/configuration` requests, by
    /// dotted section (`python` answers both `python` and
    /// `python.analysis`). `None`: every section is `null`.
    pub settings: Option<serde_json::Value>,
}

impl ServerConfig {
    pub fn rust_analyzer() -> Self {
        Self {
            id: "rust-analyzer".into(),
            command: PathBuf::from("rust-analyzer"),
            args: Vec::new(),
            settings: None,
        }
    }

    /// Pyright's language server (MIT), installed by the user with npm or
    /// pip; it needs Node.js.
    pub fn pyright() -> Self {
        Self {
            id: "pyright".into(),
            command: PathBuf::from("pyright-langserver"),
            args: vec!["--stdio".into()],
            settings: None,
        }
    }

    /// csharp-ls (MIT), a Roslyn-based C# server the user installs with
    /// `dotnet tool install --global csharp-ls`.
    pub fn csharp_ls() -> Self {
        Self {
            id: "csharp-ls".into(),
            command: PathBuf::from("csharp-ls"),
            args: Vec::new(),
            settings: None,
        }
    }
}
