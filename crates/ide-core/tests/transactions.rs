//! The shared edit transaction engine against real files and buffers.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use ide_core::config::ConfigPaths;
use ide_core::languages::lsp::lsp_types;
use ide_core::text::{EditCommand, Selection};
use ide_core::transaction::{
    Basis, ChangeRange, ChangeTarget, Conflict, EditProposal, FileChange, ProposalSource,
    TextChange,
};
use ide_core::{Ide, IdeOptions};

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    outside: PathBuf,
    config: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let base = ide_core::workspace::canonicalize(dir.path()).unwrap();
    let root = base.join("project");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/a.rs"), "fn a() { old(); }\n").unwrap();
    fs::write(root.join("src/b.rs"), "fn b() { old(); }\n").unwrap();
    fs::write(base.join("secret.rs"), "outside\n").unwrap();
    Fixture {
        outside: base.join("secret.rs"),
        config: base.join("config"),
        root,
        _dir: dir,
    }
}

fn ide(f: &Fixture) -> Ide {
    let mut ide = Ide::new(IdeOptions::new(ConfigPaths::at(&f.config)));
    ide.open_workspace(&f.root).unwrap();
    ide
}

fn proposal(changes: Vec<FileChange>) -> EditProposal {
    EditProposal {
        title: "Rename old to new".into(),
        source: ProposalSource::User,
        explanation: "test".into(),
        evidence: Vec::new(),
        changes,
    }
}

fn text(ide: &Ide, path: &std::path::Path) -> Option<String> {
    ide.documents()
        .find(|d| d.path == path)
        .map(|d| d.text.text())
}

fn all(_: usize, _: usize) -> bool {
    true
}

#[test]
fn multi_file_change_is_one_undo_per_document_and_never_saved() {
    let f = fixture();
    let mut ide = ide(&f);
    let a = ide.open_file(&f.root.join("src/a.rs")).unwrap();
    ide.set_selection(a, Selection::caret(17));
    let rev = ide.document(a).unwrap().revision();
    let new_path = f.root.join("src/c.rs");
    let p = proposal(vec![
        FileChange {
            target: ChangeTarget::Document {
                id: a,
                revision: rev,
            },
            // Two edits, given out of order.
            edits: vec![
                TextChange::chars(9..12, "new").expecting("old"),
                TextChange::chars(3..4, "alpha").expecting("a"),
            ],
        },
        FileChange {
            target: ChangeTarget::File {
                path: f.root.join("src/b.rs"),
                version: None,
            },
            edits: vec![TextChange::chars(9..12, "new")],
        },
        FileChange {
            target: ChangeTarget::NewFile {
                path: new_path.clone(),
            },
            edits: vec![TextChange::chars(0..0, "pub fn c() {}\n")],
        },
    ]);
    ide.preflight(&p).unwrap();
    let tx = ide.apply_proposal(&p, &all).unwrap();

    assert_eq!(
        ide.document(a).unwrap().text.text(),
        "fn alpha() { new(); }\n"
    );
    assert_eq!(
        ide.document(a).unwrap().selection,
        Selection::caret(21),
        "the caret follows the edits before it"
    );
    let b_path = f.root.join("src/b.rs");
    assert_eq!(text(&ide, &b_path).unwrap(), "fn b() { new(); }\n");
    assert_eq!(text(&ide, &new_path).unwrap(), "pub fn c() {}\n");
    // Buffers only: the disk is untouched and nothing exists yet.
    assert_eq!(fs::read_to_string(&b_path).unwrap(), "fn b() { old(); }\n");
    assert!(!new_path.exists());

    // Whole-transaction undo restores every file and closes what it opened.
    ide.undo_transaction(tx).unwrap();
    assert_eq!(ide.document(a).unwrap().text.text(), "fn a() { old(); }\n");
    assert!(text(&ide, &b_path).is_none());
    assert!(text(&ide, &new_path).is_none());
    assert!(ide.transactions().is_empty());

    // In one document, the whole change is a single undo step.
    let rev = ide.document(a).unwrap().revision();
    let mut again = p.clone();
    again.changes[0].target = ChangeTarget::Document {
        id: a,
        revision: rev,
    };
    ide.apply_proposal(&again, &all).unwrap();
    ide.undo(a);
    assert_eq!(ide.document(a).unwrap().text.text(), "fn a() { old(); }\n");
}

#[test]
fn any_conflict_rejects_the_whole_proposal() {
    let f = fixture();
    let mut ide = ide(&f);
    let a = ide.open_file(&f.root.join("src/a.rs")).unwrap();
    let rev = ide.document(a).unwrap().revision();
    let good = FileChange {
        target: ChangeTarget::File {
            path: f.root.join("src/b.rs"),
            version: None,
        },
        edits: vec![TextChange::chars(0..2, "FN")],
    };
    type Expect = fn(&Conflict) -> bool;
    let cases: Vec<(FileChange, Expect)> = vec![
        (
            FileChange {
                target: ChangeTarget::Document {
                    id: a,
                    revision: rev,
                },
                edits: vec![TextChange::chars(0..5, "x"), TextChange::chars(4..6, "y")],
            },
            |c| matches!(c, Conflict::Overlap(_)),
        ),
        (
            FileChange {
                target: ChangeTarget::Document {
                    id: a,
                    revision: rev,
                },
                edits: vec![TextChange::chars(1..1, "x"), TextChange::chars(1..1, "y")],
            },
            |c| matches!(c, Conflict::Overlap(_)),
        ),
        (
            FileChange {
                target: ChangeTarget::Document {
                    id: a,
                    revision: rev,
                },
                edits: vec![TextChange::chars(5..999, "x")],
            },
            |c| matches!(c, Conflict::InvalidRange { .. }),
        ),
        (
            FileChange {
                target: ChangeTarget::Document {
                    id: a,
                    revision: rev,
                },
                edits: vec![TextChange::chars(0..2, "x").expecting("zz")],
            },
            |c| matches!(c, Conflict::Mismatch { .. }),
        ),
        (
            FileChange {
                target: ChangeTarget::File {
                    path: f.root.join("src/../../secret.rs"),
                    version: None,
                },
                edits: vec![TextChange::chars(0..1, "x")],
            },
            |c| matches!(c, Conflict::OutsideWorkspace(_)),
        ),
        (
            FileChange {
                target: ChangeTarget::File {
                    path: f.outside.clone(),
                    version: None,
                },
                edits: vec![TextChange::chars(0..1, "x")],
            },
            |c| matches!(c, Conflict::OutsideWorkspace(_)),
        ),
        (
            FileChange {
                target: ChangeTarget::File {
                    path: PathBuf::from("src/b.rs"),
                    version: None,
                },
                edits: vec![TextChange::chars(0..1, "x")],
            },
            |c| matches!(c, Conflict::OutsideWorkspace(_)),
        ),
        (
            FileChange {
                target: ChangeTarget::File {
                    path: f.root.join("src"),
                    version: None,
                },
                edits: vec![TextChange::chars(0..1, "x")],
            },
            |c| matches!(c, Conflict::NotRegular { .. }),
        ),
        (
            FileChange {
                target: ChangeTarget::NewFile {
                    path: f.root.join("src/a.rs"),
                },
                edits: Vec::new(),
            },
            |c| matches!(c, Conflict::Exists(_)),
        ),
        (
            FileChange {
                target: ChangeTarget::NewFile {
                    path: f.root.join("src/n.rs"),
                },
                edits: vec![TextChange::chars(0..3, "x")],
            },
            |c| matches!(c, Conflict::InvalidRange { .. } | Conflict::NewFileEdit(_)),
        ),
    ];
    for (bad, expected) in cases {
        let p = proposal(vec![good.clone(), bad.clone()]);
        let conflicts = ide.apply_proposal(&p, &all).unwrap_err();
        assert!(conflicts.iter().any(expected), "{bad:?}: {conflicts:?}");
        assert_eq!(ide.document(a).unwrap().text.text(), "fn a() { old(); }\n");
        assert!(
            text(&ide, &f.root.join("src/b.rs")).is_none(),
            "no half-applied buffers"
        );
    }
    // The same file twice.
    let p = proposal(vec![good.clone(), good]);
    assert!(matches!(
        ide.apply_proposal(&p, &all).unwrap_err()[0],
        Conflict::Duplicate(_)
    ));
}

#[cfg(unix)]
#[test]
fn links_are_never_edited_through() {
    let f = fixture();
    let mut ide = ide(&f);
    let link = f.root.join("src/link.rs");
    std::os::unix::fs::symlink(&f.outside, &link).unwrap();
    let p = proposal(vec![FileChange {
        target: ChangeTarget::File {
            path: link,
            version: None,
        },
        edits: vec![TextChange::chars(0..1, "x")],
    }]);
    let conflicts = ide.apply_proposal(&p, &all).unwrap_err();
    assert!(
        matches!(conflicts[0], Conflict::NotRegular { .. }),
        "{conflicts:?}"
    );
    assert_eq!(fs::read_to_string(&f.outside).unwrap(), "outside\n");
}

#[test]
fn stale_documents_rebase_only_when_unambiguous() {
    let f = fixture();
    let mut ide = ide(&f);
    let a = ide.open_file(&f.root.join("src/a.rs")).unwrap();
    let rev = ide.document(a).unwrap().revision();
    let change = |edit: TextChange| {
        proposal(vec![FileChange {
            target: ChangeTarget::Document {
                id: a,
                revision: rev,
            },
            edits: vec![edit],
        }])
    };
    // The user typed at the end of the file after the proposal was made.
    ide.set_selection(a, Selection::caret(18));
    ide.edit(a, EditCommand::Type("// x".into()));
    // Without expected text the change cannot be trusted.
    let err = ide
        .apply_proposal(&change(TextChange::chars(9..12, "new")), &all)
        .unwrap_err();
    assert!(matches!(err[0], Conflict::Stale(_)));
    // With it, and the text still in place, it applies.
    ide.apply_proposal(
        &change(TextChange::chars(9..12, "new").expecting("old")),
        &all,
    )
    .unwrap();
    assert_eq!(
        ide.document(a).unwrap().text.text(),
        "fn a() { new(); }\n// x"
    );
    // An edit that moved the text makes it stale.
    let rev2 = ide.document(a).unwrap().revision();
    ide.set_selection(a, Selection::caret(0));
    ide.edit(a, EditCommand::Type("//".into()));
    let p = proposal(vec![FileChange {
        target: ChangeTarget::Document {
            id: a,
            revision: rev2,
        },
        edits: vec![TextChange::chars(9..12, "old").expecting("new")],
    }]);
    assert!(matches!(
        ide.apply_proposal(&p, &all).unwrap_err()[0],
        Conflict::Stale(_)
    ));
}

#[test]
fn unsaved_text_is_never_overridden_by_disk_based_edits() {
    let f = fixture();
    let mut ide = ide(&f);
    let path = f.root.join("src/a.rs");
    let a = ide.open_file(&path).unwrap();
    let version = ide.document(a).unwrap().disk_version().unwrap();
    ide.edit(a, EditCommand::Type("mine ".into()));
    let p = proposal(vec![FileChange {
        target: ChangeTarget::File {
            path,
            version: Some(version),
        },
        edits: vec![TextChange::chars(0..2, "FN")],
    }]);
    assert!(matches!(
        ide.apply_proposal(&p, &all).unwrap_err()[0],
        Conflict::Unsaved(_)
    ));
    assert!(ide.document(a).unwrap().text.text().starts_with("mine fn"));
}

#[test]
fn partial_acceptance_applies_only_chosen_edits() {
    let f = fixture();
    let mut ide = ide(&f);
    let a = ide.open_file(&f.root.join("src/a.rs")).unwrap();
    let rev = ide.document(a).unwrap().revision();
    let p = proposal(vec![
        FileChange {
            target: ChangeTarget::Document {
                id: a,
                revision: rev,
            },
            edits: vec![
                TextChange::chars(0..2, "FN"),
                TextChange::chars(9..12, "new"),
            ],
        },
        FileChange {
            target: ChangeTarget::File {
                path: f.root.join("src/b.rs"),
                version: None,
            },
            edits: vec![TextChange::chars(0..2, "FN")],
        },
    ]);
    ide.apply_proposal(&p, &|change, edit| change == 0 && edit == 1)
        .unwrap();
    assert_eq!(ide.document(a).unwrap().text.text(), "fn a() { new(); }\n");
    assert!(
        text(&ide, &f.root.join("src/b.rs")).is_none(),
        "rejected file untouched"
    );
}

#[test]
fn transaction_undo_refuses_after_later_edits() {
    let f = fixture();
    let mut ide = ide(&f);
    let a = ide.open_file(&f.root.join("src/a.rs")).unwrap();
    let rev = ide.document(a).unwrap().revision();
    let p = proposal(vec![
        FileChange {
            target: ChangeTarget::Document {
                id: a,
                revision: rev,
            },
            edits: vec![TextChange::chars(0..2, "FN")],
        },
        FileChange {
            target: ChangeTarget::File {
                path: f.root.join("src/b.rs"),
                version: None,
            },
            edits: vec![TextChange::chars(0..2, "FN")],
        },
    ]);
    let tx = ide.apply_proposal(&p, &all).unwrap();
    let b_path = f.root.join("src/b.rs");
    let b = ide.documents().find(|d| d.path == b_path).unwrap().id;
    ide.set_selection(b, Selection::caret(0));
    ide.edit(b, EditCommand::Type("x".into()));
    let err = ide.undo_transaction(tx).unwrap_err();
    assert!(matches!(err[0], Conflict::Stale(_)));
    assert!(
        ide.document(a).unwrap().text.text().starts_with("FN"),
        "nothing undone"
    );
    assert!(ide.document(b).unwrap().text.text().starts_with("xFN"));
}

#[test]
fn saving_a_transaction_reports_each_file_and_never_clobbers_new_files() {
    let f = fixture();
    let mut ide = ide(&f);
    let new_path = f.root.join("src/new.rs");
    let p = proposal(vec![
        FileChange {
            target: ChangeTarget::File {
                path: f.root.join("src/b.rs"),
                version: None,
            },
            edits: vec![TextChange::chars(0..2, "FN")],
        },
        FileChange {
            target: ChangeTarget::NewFile {
                path: new_path.clone(),
            },
            edits: vec![TextChange::chars(0..0, "new\n")],
        },
    ]);
    let tx = ide.apply_proposal(&p, &all).unwrap();
    // Someone else creates the new file first.
    fs::write(&new_path, "theirs\n").unwrap();
    let report = ide.save_transaction(tx);
    assert_eq!(report.saved.len(), 1);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(
        fs::read_to_string(&new_path).unwrap(),
        "theirs\n",
        "not overwritten"
    );
    assert_eq!(
        fs::read_to_string(f.root.join("src/b.rs")).unwrap(),
        "FN b() { old(); }\n"
    );
    let new_doc = ide.documents().find(|d| d.path == new_path).unwrap();
    assert!(new_doc.is_dirty(), "the unsaved buffer keeps the change");
}

#[test]
// `WorkspaceEdit` is keyed by `Uri`, whose lazy parse cache trips this lint;
// the keys are never mutated.
#[allow(clippy::mutable_key_type)]
fn language_server_edits_use_the_same_engine() {
    let f = fixture();
    let mut ide = ide(&f);
    let a_path = f.root.join("src/a.rs");
    let a = ide.open_file(&a_path).unwrap();
    let uri = |p: &std::path::Path| ide_core::languages::lsp::path_to_uri(p).unwrap();
    let edit = |line, start, end, text: &str| lsp_types::TextEdit {
        range: lsp_types::Range::new(
            lsp_types::Position::new(line, start),
            lsp_types::Position::new(line, end),
        ),
        new_text: text.into(),
    };
    let mut changes = HashMap::new();
    changes.insert(uri(&a_path), vec![edit(0, 9, 12, "new")]);
    changes.insert(uri(&f.root.join("src/b.rs")), vec![edit(0, 9, 12, "new")]);
    let workspace_edit = lsp_types::WorkspaceEdit {
        changes: Some(changes),
        ..Default::default()
    };
    let p = ide
        .proposal_from_lsp("rust-analyzer", "Rename", &workspace_edit)
        .unwrap();
    assert_eq!(
        p.source,
        ProposalSource::LanguageServer("rust-analyzer".into())
    );
    ide.apply_proposal(&p, &all).unwrap();
    assert_eq!(ide.document(a).unwrap().text.text(), "fn a() { new(); }\n");
    assert_eq!(
        text(&ide, &f.root.join("src/b.rs")).unwrap(),
        "fn b() { new(); }\n"
    );

    // A versioned edit for a version the server never saw is stale.
    let versioned = lsp_types::WorkspaceEdit {
        document_changes: Some(lsp_types::DocumentChanges::Edits(vec![
            lsp_types::TextDocumentEdit {
                text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                    uri: uri(&a_path),
                    version: Some(1),
                },
                edits: vec![lsp_types::OneOf::Left(edit(0, 0, 2, "FN"))],
            },
        ])),
        ..Default::default()
    };
    assert!(matches!(
        ide.proposal_from_lsp("rust-analyzer", "Fix", &versioned),
        Err(Conflict::Stale(_))
    ));
    // Deleting files through a server is refused.
    let delete = lsp_types::WorkspaceEdit {
        document_changes: Some(lsp_types::DocumentChanges::Operations(vec![
            lsp_types::DocumentChangeOperation::Op(lsp_types::ResourceOp::Delete(
                lsp_types::DeleteFile {
                    uri: uri(&a_path),
                    options: None,
                },
            )),
        ])),
        ..Default::default()
    };
    assert!(
        ide.proposal_from_lsp("rust-analyzer", "Delete", &delete)
            .is_err()
    );
}

fn closed_edit(f: &Fixture, file: &str) -> FileChange {
    FileChange {
        target: ChangeTarget::File {
            path: f.root.join(file),
            version: None,
        },
        edits: vec![TextChange::chars(9..12, "new")],
    }
}

/// A closed file previewed from disk, then changed on disk (or opened and
/// edited) before Apply: the reviewed apply refuses and changes nothing,
/// while a review that still matches applies exactly what it showed.
#[test]
fn a_target_changed_after_review_is_refused() {
    let f = fixture();
    let mut ide = ide(&f);
    let p = proposal(vec![
        closed_edit(&f, "src/a.rs"),
        closed_edit(&f, "src/b.rs"),
    ]);
    let reviewed = ide.preview_proposal(&p).unwrap();
    assert!(matches!(reviewed[0].basis, Basis::Disk(_)));
    assert_eq!(reviewed[0].edits[0].after, "fn a() { new(); }");

    // Another program rewrites a.rs while the review is open: the same
    // offsets now point at different text.
    fs::write(f.root.join("src/a.rs"), "// header\nfn a() { old(); }\n").unwrap();
    let conflicts = ide.apply_reviewed(&p, &all, &reviewed).unwrap_err();
    assert!(
        conflicts.iter().all(|c| matches!(c, Conflict::Stale(_))) && conflicts.len() == 1,
        "{conflicts:?}"
    );
    assert_eq!(ide.documents().count(), 0, "nothing was opened or changed");

    // Opened and edited during the review: refused too.
    let reviewed = ide.preview_proposal(&p).unwrap();
    let b = ide.open_file(&f.root.join("src/b.rs")).unwrap();
    ide.edit(b, EditCommand::Type("// typed\n".into()));
    assert!(ide.apply_reviewed(&p, &all, &reviewed).is_err());
    assert_eq!(
        text(&ide, &f.root.join("src/b.rs")).unwrap(),
        "// typed\nfn b() { old(); }\n"
    );

    // A fresh review applies what it shows, partially accepted.
    let reviewed = ide.preview_proposal(&p).unwrap();
    assert!(matches!(reviewed[1].basis, Basis::Document(..)));
    let only_a = |change: usize, _: usize| change == 0;
    ide.apply_reviewed(&p, &only_a, &reviewed).unwrap();
    assert_eq!(
        text(&ide, &f.root.join("src/a.rs")).unwrap(),
        "// headernew a() { old(); }\n",
        "the offsets the new preview showed"
    );
    assert_eq!(
        text(&ide, &f.root.join("src/b.rs")).unwrap(),
        "// typed\nfn b() { old(); }\n"
    );
}

#[test]
fn oversize_proposals_are_refused_before_anything_changes() {
    let f = fixture();
    let mut ide = ide(&f);
    let a = ide.open_file(&f.root.join("src/a.rs")).unwrap();
    let rev = ide.document(a).unwrap().revision();
    let many = proposal(vec![FileChange {
        target: ChangeTarget::Document {
            id: a,
            revision: rev,
        },
        edits: (0..ide_core::transaction::MAX_PROPOSAL_EDITS + 1)
            .map(|_| TextChange::chars(0..0, "x"))
            .collect(),
    }]);
    let huge = proposal(vec![FileChange {
        target: ChangeTarget::Document {
            id: a,
            revision: rev,
        },
        edits: vec![TextChange::chars(
            0..0,
            "x".repeat(ide_core::transaction::MAX_PROPOSAL_TEXT_BYTES + 1),
        )],
    }]);
    for p in [many, huge] {
        let conflicts = ide.apply_proposal(&p, &all).unwrap_err();
        assert!(
            matches!(conflicts[..], [Conflict::TooLarge(_)]),
            "{conflicts:?}"
        );
        assert!(ide.preview_proposal(&p).is_err());
    }
    assert_eq!(ide.document(a).unwrap().revision(), rev);
}

/// An alias of an open file (a link to it) and a position inside a UTF-16
/// surrogate pair are refused; the whole proposal then changes nothing.
#[test]
fn aliases_and_split_surrogates_reject_the_whole_proposal() {
    let f = fixture();
    fs::write(f.root.join("src/emoji.rs"), "let s = \"😀\";\n").unwrap();
    let mut ide = ide(&f);
    let emoji = ide.open_file(&f.root.join("src/emoji.rs")).unwrap();
    let rev = ide.document(emoji).unwrap().revision();
    let split = FileChange {
        target: ChangeTarget::Document {
            id: emoji,
            revision: rev,
        },
        // Column 10 is between the two UTF-16 units of the emoji.
        edits: vec![TextChange {
            range: ChangeRange::Utf16(
                ide_core::text::Utf16Position {
                    line: 0,
                    character: 10,
                },
                ide_core::text::Utf16Position {
                    line: 0,
                    character: 10,
                },
            ),
            new_text: "x".into(),
            expected: None,
        }],
    };
    let conflicts = ide
        .apply_proposal(&proposal(vec![closed_edit(&f, "src/a.rs"), split]), &all)
        .unwrap_err();
    assert!(
        conflicts
            .iter()
            .any(|c| matches!(c, Conflict::InvalidRange { .. })),
        "{conflicts:?}"
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(f.root.join("src/a.rs"), f.root.join("src/alias.rs")).unwrap();
        let a = ide.open_file(&f.root.join("src/a.rs")).unwrap();
        let rev_a = ide.document(a).unwrap().revision();
        let p = proposal(vec![
            FileChange {
                target: ChangeTarget::Document {
                    id: a,
                    revision: rev_a,
                },
                edits: vec![TextChange::chars(0..2, "FN")],
            },
            closed_edit(&f, "src/alias.rs"),
        ]);
        assert!(ide.apply_proposal(&p, &all).is_err());
        assert_eq!(ide.document(a).unwrap().revision(), rev_a);
    }
    assert_eq!(ide.document(emoji).unwrap().revision(), rev);
    assert!(text(&ide, &f.root.join("src/a.rs")).is_none_or(|t| t == "fn a() { old(); }\n"));
}
