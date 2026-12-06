"""Tests for the CI selection rules. Run: python3 -m unittest discover -s tools/ci"""

import tempfile
import textwrap
import unittest
from pathlib import Path

import selection as ci

WS = ci.load_workspace()
EVERY = sorted(WS)
TEXT_DEPENDANTS = ["axiom-desktop", "axiom-perf", "ide-core", "ide-languages", "ide-text"]
AI_DEPENDANTS = ["axiom-desktop", "axiom-perf", "ide-ai", "ide-core"]


def plan(event, changed, **kw):
    return ci.plan(event, changed=changed, packages=WS, **kw)


class Events(unittest.TestCase):
    def test_branch_push_is_fast_and_affected_only(self):
        p = plan("push", ["crates/ide-text/src/lib.rs"], ref="refs/heads/feature")
        self.assertEqual(p["tier"], "fast")
        self.assertEqual(p["packages"].split(), TEXT_DEPENDANTS)
        self.assertFalse(p["desktop_smoke"] or p["other_os"] or p["dependencies"])

    def test_draft_pull_request_relies_on_branch_push(self):
        p = plan("pull_request", ["crates/ide-text/src/lib.rs"], draft=True)
        self.assertEqual(p["tier"], "none")
        self.assertFalse(p["rust"])
        self.assertIn("draft", p["reason"])

    def test_draft_from_fork_gets_fast_validation(self):
        p = plan("pull_request", ["crates/ide-text/src/lib.rs"], draft=True, fork=True)
        self.assertEqual(p["tier"], "fast")

    def test_ready_pull_request_is_deep_with_smoke_os_matrix_and_audit(self):
        p = plan("pull_request", ["crates/ide-ai/src/lib.rs"])
        self.assertEqual(p["tier"], "deep")
        # ide-core hosts AI (ADR 0008), so its dependants are affected too.
        self.assertEqual(p["packages"].split(), AI_DEPENDANTS)
        self.assertTrue(p["desktop_smoke"] and p["other_os"] and p["dependencies"])
        self.assertFalse(p["other_os_tests"])
        self.assertFalse(p["docs"], "the docs workflow builds docs on pull requests")

    def test_merge_queue_is_deep(self):
        self.assertEqual(plan("merge_group", ["crates/ide-ai/src/lib.rs"])["tier"], "deep")

    def test_main_push_is_affected_smoke(self):
        p = plan("push", ["apps/desktop/src/app.rs"], ref="refs/heads/main")
        self.assertEqual(p["tier"], "main")
        self.assertEqual(p["packages"], "axiom-desktop")
        self.assertTrue(p["desktop_smoke"])
        self.assertFalse(p["other_os"])
        self.assertFalse(plan("push", ["docs/a.md"], ref="refs/heads/main")["docs"], "docs.yml publishes main")

    def test_schedule_is_extended_and_everything(self):
        p = plan("schedule", None)
        self.assertEqual(p["tier"], "extended")
        self.assertEqual(p["packages"].split(), EVERY)
        self.assertTrue(p["other_os_tests"] and p["real_toolchains"] and p["docs"])

    def test_manual_run_uses_requested_tier_on_everything(self):
        p = plan("workflow_dispatch", None, requested_tier="extended")
        self.assertEqual((p["tier"], p["packages"].split()), ("extended", EVERY))
        self.assertEqual(plan("workflow_dispatch", None)["tier"], "deep")
        with self.assertRaises(ci.PlanError):
            plan("workflow_dispatch", None, requested_tier="none")

    def test_unknown_event_is_refused(self):
        with self.assertRaises(ci.PlanError):
            plan("issue_comment", [])


class Impact(unittest.TestCase):
    def test_shared_dependency_change_tests_everything_and_audits(self):
        for path in ["Cargo.lock", "Cargo.toml", "rust-toolchain.toml", "deny.toml"]:
            p = plan("push", [path], ref="refs/heads/x")
            self.assertEqual(p["packages"].split(), EVERY, path)
            self.assertTrue(p["dependencies"], path)

    def test_member_manifest_change_audits_dependencies(self):
        p = plan("push", ["crates/ide-ai/Cargo.toml"], ref="refs/heads/x")
        self.assertTrue(p["dependencies"])
        # ide-core hosts AI (ADR 0008), so its dependants are affected too.
        self.assertEqual(p["packages"].split(), AI_DEPENDANTS)

    def test_workflow_or_selector_change_tests_everything(self):
        for path in [".github/workflows/ci.yml", "tools/ci/selection.py", "extensions/x/a.toml", "new-top-level.rs"]:
            self.assertEqual(plan("push", [path], ref="refs/heads/x")["packages"].split(), EVERY, path)

    def test_unknown_range_tests_everything(self):
        p = plan("push", None, ref="refs/heads/x")
        self.assertEqual(p["packages"].split(), EVERY)
        self.assertIn("unknown", p["reason"])

    def test_docs_only_builds_docs_and_no_rust(self):
        p = plan("push", ["docs/docs/vision.md"], ref="refs/heads/x")
        self.assertFalse(p["rust"])
        self.assertTrue(p["docs"])

    def test_inert_files_select_nothing(self):
        p = plan("push", ["README.md", "next-impl/007-x.md", ".skills/a/SKILL.md"], ref="refs/heads/x")
        self.assertFalse(p["rust"] or p["docs"] or p["dependencies"])

    def test_code_and_docs_together_still_test_code(self):
        p = plan("pull_request", ["docs/docs/a.md", "crates/ide-process/src/lib.rs"])
        self.assertIn("ide-process", p["packages"].split())
        self.assertIn("ide-core", p["packages"].split(), "transitive dependant")

    def test_transitive_dependants(self):
        self.assertEqual(sorted(ci.dependants(WS, {"ide-process"})),
                         ["axiom-desktop", "axiom-perf", "ide-core", "ide-debug", "ide-languages",
                          "ide-process", "ide-terminal"])
        self.assertEqual(sorted(ci.dependants(WS, {"axiom-perf"})), ["axiom-perf"])

    def test_dev_dependencies_count(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            (root / "Cargo.toml").write_text(textwrap.dedent('''
                [workspace]
                members = ["a", "b"]
                [workspace.dependencies]
                a = { path = "a" }
            '''))
            for name, extra in [("a", ""), ("b", '[dev-dependencies]\na.workspace = true\n')]:
                (root / name / "src").mkdir(parents=True)
                (root / name / "Cargo.toml").write_text(f'[package]\nname = "{name}"\n{extra}')
            ws = ci.load_workspace(root)
            self.assertEqual(ci.dependants(ws, {"a"}), {"a", "b"})


class Ranges(unittest.TestCase):
    def test_new_branch_or_missing_commit_means_unknown(self):
        self.assertIsNone(ci.changed_files(ci.ZERO_SHA, "HEAD"))
        self.assertIsNone(ci.changed_files("", "HEAD"))
        self.assertIsNone(ci.changed_files("f" * 40, "HEAD"), "force-pushed away")

    def test_real_range_lists_files(self):
        files = ci.changed_files("HEAD~1", "HEAD")
        if files is None:
            self.skipTest("shallow clone without a parent commit")
        self.assertIsInstance(files, list)


class Tiers(unittest.TestCase):
    def test_repository_targets_are_all_classified(self):
        tiers = ci.load_tiers(WS)
        for name, pkg in WS.items():
            self.assertEqual(sorted(tiers[name]["fast"] + tiers[name]["deep"]), pkg["tests"])

    def test_unclassified_target_is_refused(self):
        ws = {k: dict(v) for k, v in WS.items()}
        ws["ide-text"] = dict(ws["ide-text"], tests=["brand_new"])
        with self.assertRaisesRegex(ci.PlanError, "unclassified"):
            ci.load_tiers(ws)

    def test_fast_commands_are_unit_plus_fast_targets(self):
        cmds = ci.test_commands("fast", ["ide-core", "axiom-desktop"], WS)
        tiers = ci.load_tiers(WS)["ide-core"]
        core = next(c for c in cmds if "ide-core" in c)
        self.assertEqual(core[:7], ["cargo", "test", "--locked", "-p", "ide-core", "--lib", "--bins"])
        self.assertEqual(core[7:], [arg for t in tiers["fast"] for arg in ("--test", t)])
        self.assertIn("session", tiers["fast"])
        for deep in tiers["deep"]:
            self.assertNotIn(deep, core)
        desktop = next(c for c in cmds if "axiom-desktop" in c)
        self.assertNotIn("--lib", desktop, "binary-only package")

    def test_deep_runs_every_target(self):
        cmds = ci.test_commands("deep", ["ide-core", "ide-text"], WS)
        self.assertEqual(cmds, [["cargo", "test", "--locked", "-p", "ide-core", "-p", "ide-text"]])

    def test_extended_repeats_timing_sensitive_suites(self):
        cmds = ci.test_commands("extended", ["ide-languages"], WS)
        self.assertEqual(sum("lsp_lifecycle" in c for c in cmds), 4)

    def test_nothing_selected_runs_nothing(self):
        self.assertEqual(ci.test_commands("fast", [], WS), [])
        self.assertEqual(ci.test_commands("none", ["ide-text"], WS), [])


if __name__ == "__main__":
    unittest.main()
