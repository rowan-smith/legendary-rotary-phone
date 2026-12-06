//! Contextual AI commands: what each one asks, which context it needs and
//! whether it answers with prose or a reviewable edit proposal.

use crate::host::ContextRequest;
use crate::registry::Purpose;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AiCommand {
    ExplainSelection,
    ExplainSymbol,
    ExplainDiagnostic,
    SuggestFix,
    GenerateTests,
    ReviewChanges,
    ExplainBuildFailure,
    ExplainTestFailure,
    ExplainDebuggerState,
    /// Explain Sorite's deterministic prediction for the paused frame.
    ExplainPrediction,
    /// Suggest the cause of the stop and propose a source fix with a
    /// regression test (a normal reviewed edit proposal).
    DebugFix,
}

/// What debugger answers must keep apart.
const DEBUG_RULES: &str = " Keep three things apart and label them: what was observed in the paused program, what Sorite predicted deterministically (labelled as a prediction), and your own hypotheses (label each as a hypothesis). Do not suggest evaluating expressions or controlling the debugger.";

/// Where the user is when a command runs. The host fills it in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandSite {
    pub document: Option<u64>,
    /// 1-based caret line.
    pub line: Option<u32>,
    pub has_selection: bool,
    /// The most recent finished task run, if any.
    pub last_run: Option<u64>,
}

impl AiCommand {
    pub const ALL: [AiCommand; 11] = [
        AiCommand::ExplainSelection,
        AiCommand::ExplainSymbol,
        AiCommand::ExplainDiagnostic,
        AiCommand::SuggestFix,
        AiCommand::GenerateTests,
        AiCommand::ReviewChanges,
        AiCommand::ExplainBuildFailure,
        AiCommand::ExplainTestFailure,
        AiCommand::ExplainDebuggerState,
        AiCommand::ExplainPrediction,
        AiCommand::DebugFix,
    ];

    pub fn title(self) -> &'static str {
        match self {
            AiCommand::ExplainSelection => "Explain selection",
            AiCommand::ExplainSymbol => "Explain symbol",
            AiCommand::ExplainDiagnostic => "Explain diagnostics",
            AiCommand::SuggestFix => "Suggest a fix",
            AiCommand::GenerateTests => "Generate tests",
            AiCommand::ReviewChanges => "Review changes",
            AiCommand::ExplainBuildFailure => "Explain build failure",
            AiCommand::ExplainTestFailure => "Explain test failure",
            AiCommand::ExplainDebuggerState => "Explain debugger state",
            AiCommand::ExplainPrediction => "Explain prediction",
            AiCommand::DebugFix => "Suggest a fix from the debugger",
        }
    }

    /// Commands that answer with an edit proposal use the edit route and
    /// the strict proposal format.
    pub fn proposes_edits(self) -> bool {
        matches!(
            self,
            AiCommand::SuggestFix | AiCommand::GenerateTests | AiCommand::DebugFix
        )
    }

    pub fn purpose(self) -> Purpose {
        if self.proposes_edits() {
            Purpose::Edit
        } else {
            Purpose::Chat
        }
    }

    /// What the command asks, in words sent to the model.
    pub fn question(self) -> String {
        let base = match self {
            AiCommand::ExplainSelection => "Explain this code.",
            AiCommand::ExplainSymbol => "Explain what this definition does and how it is used.",
            AiCommand::ExplainDiagnostic => {
                "Explain these diagnostics and what causes them, citing the code."
            }
            AiCommand::SuggestFix => "Propose a minimal fix for the diagnostics in this code.",
            AiCommand::GenerateTests => {
                "Propose unit tests for this code, following the project's existing test style."
            }
            AiCommand::ReviewChanges => "Review these uncommitted changes for bugs and risks.",
            AiCommand::ExplainBuildFailure => "Explain why this build failed and how to fix it.",
            AiCommand::ExplainTestFailure => "Explain why these tests failed and how to fix them.",
            AiCommand::ExplainDebuggerState => {
                "Explain the current debugger state: why execution stopped here, what the exception \
                 or values show and where the cause probably is."
            }
            AiCommand::ExplainPrediction => {
                "Explain Sorite's prediction for the paused frame: what it expects the next \
                 statements to do, from which observed values, and what it assumes."
            }
            AiCommand::DebugFix => {
                "From the paused state, suggest the most likely cause, then propose a minimal \
                 source fix and a regression test that would have caught it."
            }
        };
        if self.is_debugger() {
            format!("{base}{DEBUG_RULES}")
        } else {
            base.to_owned()
        }
    }

    /// Commands that share the paused debugger's state (needing its own
    /// permission).
    pub fn is_debugger(self) -> bool {
        matches!(
            self,
            AiCommand::ExplainDebuggerState | AiCommand::ExplainPrediction | AiCommand::DebugFix
        )
    }

    /// The context the command needs at `site`, or why it cannot run
    /// there. Missing capabilities of the host (for example version
    /// control) are reported when the context is assembled.
    pub fn context(self, site: &CommandSite) -> Result<Vec<ContextRequest>, String> {
        let document = || {
            site.document
                .ok_or_else(|| "open a document first".to_owned())
        };
        let line = site.line.unwrap_or(1);
        Ok(match self {
            AiCommand::ExplainSelection => {
                if !site.has_selection {
                    return Err("select some code first".into());
                }
                vec![ContextRequest::Selection {
                    document: document()?,
                }]
            }
            AiCommand::ExplainSymbol => vec![ContextRequest::SymbolAt {
                document: document()?,
                line,
            }],
            AiCommand::ExplainDiagnostic | AiCommand::SuggestFix => {
                let document = document()?;
                let code = if site.has_selection {
                    ContextRequest::Selection { document }
                } else {
                    ContextRequest::SymbolAt { document, line }
                };
                vec![
                    ContextRequest::Diagnostics {
                        document: Some(document),
                    },
                    code,
                    ContextRequest::Document {
                        document,
                        around_line: Some(line),
                    },
                ]
            }
            AiCommand::GenerateTests => {
                let document = document()?;
                vec![
                    if site.has_selection {
                        ContextRequest::Selection { document }
                    } else {
                        ContextRequest::SymbolAt { document, line }
                    },
                    ContextRequest::Projects,
                ]
            }
            AiCommand::ReviewChanges => vec![ContextRequest::GitChanges],
            AiCommand::ExplainBuildFailure | AiCommand::ExplainTestFailure => {
                let run = site
                    .last_run
                    .ok_or_else(|| "run a build or test task first".to_owned())?;
                vec![
                    ContextRequest::TaskResult { run },
                    ContextRequest::Diagnostics { document: None },
                ]
            }
            AiCommand::ExplainDebuggerState | AiCommand::ExplainPrediction => {
                vec![ContextRequest::DebugSnapshot]
            }
            AiCommand::DebugFix => vec![
                ContextRequest::DebugSnapshot,
                ContextRequest::Document {
                    document: document()?,
                    around_line: Some(line),
                },
            ],
        })
    }
}
