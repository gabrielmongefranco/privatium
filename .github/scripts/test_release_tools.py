# Project:  Privatium™  |  File: .github/scripts/test_release_tools.py
# Authors:  Gabriel Mongefranco (@gabrielmongefranco)
# Created:  2026-09-05  |  Modified: 2026-12-28
# Summary:  Verify release archive layout and the exact-commit CI prerequisite, including
#           the wait for a run still in progress and the refusal of a one-platform run,
#           and that the workflows name outside actions by commit and keep no token.
#           See main README.md for full license information.

import re
import tempfile
import unittest
import zipfile
import tarfile
from pathlib import Path

from release_tools import (ASSETS, EXAMPLE_APPS, PORTABLE_README, RELEASE_CI_JOBS, PendingCI, package,
                           package_portable, require_ci, wait_for_ci)


def every_platform_passed(run_id):
    """The jobs of a run that passed on all three platforms, plus the Linux-only jobs."""
    names = [*RELEASE_CI_JOBS, "stable", "licences and advisories"]
    return [dict(name=name, conclusion="success") for name in names]


class ReleaseTests(unittest.TestCase):
    def test_release_assets_name_the_four_archives_including_the_portable_zip(self):
        """The names the workflow attaches are the names package() and package_portable() write."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            written = set()
            for os_name, binary in [("Linux", "privatium"), ("macOS", "privatium"), ("Windows", "privatium.exe")]:
                source = root / os_name
                source.mkdir()
                (source / binary).write_bytes(b"synthetic binary\x00\xff")
                written.add(package(os_name, source, root / "dist").name)
            apps = root / "apps"
            for slug in EXAMPLE_APPS:
                (apps / slug).mkdir(parents=True)
                (apps / slug / "app.toml").write_text(f'[app]\nslug = "{slug}"\n')
            written.add(package_portable(root / "Windows", root / "dist", apps).name)
            self.assertEqual(set(ASSETS), written)
            self.assertEqual(len(ASSETS), 4)
            self.assertIn("privatium-windows-portable.zip", ASSETS)
            self.assertEqual(len(set(ASSETS)), len(ASSETS), "no name twice")
            self.assertTrue(all(name.startswith("privatium") for name in ASSETS), "the download pattern")

    def test_portable_zip_packages_every_example_app_the_binary_carries(self):
        """A first run writes no example into an apps folder that already holds one, so an
        example the portable zip leaves out never reaches its owner."""
        examples = Path(__file__).resolve().parents[2] / "crates" / "privatium-core" / "src" / "app" / "examples.rs"
        declared = re.search(r"pub const SLUGS: \[&str; \d+\] = \[([^\]]*)\];", examples.read_text(encoding="utf-8"))
        self.assertIsNotNone(declared, "the SLUGS list in app/examples.rs")
        self.assertEqual(EXAMPLE_APPS, tuple(re.findall(r'"([^"]+)"', declared.group(1))))

    def test_portable_readme_counts_the_example_apps_the_zip_holds(self):
        count = {3: "three", 4: "four", 5: "five", 6: "six"}[len(EXAMPLE_APPS)]
        self.assertIn(f"{count} examples to start with", PORTABLE_README)

    def test_portable_readme_warns_against_running_a_copy_on_another_computer(self):
        """The folder holds the node's keys, and this file is the one a portable owner is
        sure to see, so it carries the rule and says where the backup steps are."""
        text = " ".join(PORTABLE_README.split())
        self.assertIn("Never run a copy of this folder on another computer", text)
        self.assertIn("join the two", text)
        self.assertIn("docs/backup-and-restore.md", text)

    def test_portable_zip_holds_the_binary_the_readme_and_the_example_apps(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "release"
            source.mkdir()
            (source / "privatium.exe").write_bytes(b"synthetic binary\x00\xff")
            apps = root / "apps"
            for slug in EXAMPLE_APPS:
                (apps / slug / "views").mkdir(parents=True)
                (apps / slug / "app.toml").write_text(f'[app]\nslug = "{slug}"\n')
                (apps / slug / "views" / "index.lsp").write_text("<h1>x</h1>")
            (apps / "_lint" / "fail").mkdir(parents=True)
            (apps / "_lint" / "fail" / "app.toml").write_text("excluded")
            (apps / "README.md").write_text("excluded")
            result = package_portable(source, root / "dist", apps)
            self.assertEqual(result.name, "privatium-windows-portable.zip")
            with zipfile.ZipFile(result) as bundle:
                names = bundle.namelist()
                self.assertEqual(names[0], "privatium.exe")
                self.assertEqual(bundle.getinfo("privatium.exe").external_attr >> 16 & 0o777, 0o755)
                self.assertIn("README.txt", names)
                readme = bundle.read("README.txt").decode()
                self.assertIn("privatium-data", readme)
                # The backup advice names the data folder and the two rules of the backup
                # guide, and never says to copy the whole folder, identity included.
                self.assertIn("privatium-data\\data", readme)
                self.assertIn("joined into one cluster", readme)
                self.assertIn("identity included, on a second", readme)
                self.assertIn("docs/backup-and-restore.md", readme)
                self.assertNotIn("Back up by copying this whole folder", readme)
                for slug in EXAMPLE_APPS:
                    self.assertIn(f"privatium-data/apps/{slug}/app.toml", names)
                    self.assertIn(f"privatium-data/apps/{slug}/views/index.lsp", names)
                self.assertFalse(any("_lint" in n or n.endswith("apps/README.md") for n in names), names)
                self.assertEqual(len(names), 2 + 2 * len(EXAMPLE_APPS))
            with self.assertRaises(FileNotFoundError):
                package_portable(source, root / "dist", root / "no-apps")
            with self.assertRaises(FileNotFoundError):
                package_portable(root / "no-binary", root / "dist", apps)

    def test_archives_contain_only_the_original_binary(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for os_name, archive, binary in [
                ("Linux", "privatium-linux.tar.gz", "privatium"),
                ("macOS", "privatium-mac.zip", "privatium"),
                ("Windows", "privatium-windows.zip", "privatium.exe"),
            ]:
                source = root / os_name
                source.mkdir()
                (source / binary).write_bytes(b"synthetic binary\x00\xff")
                (source / "unrelated.pdb").write_text("excluded")
                result = package(os_name, source, root / "dist")
                self.assertEqual(result.name, archive)
                if os_name == "Linux":
                    with tarfile.open(result) as bundle:
                        self.assertEqual(bundle.getnames(), [binary])
                        self.assertEqual(bundle.extractfile(binary).read(), (source / binary).read_bytes())
                        self.assertEqual(bundle.getmember(binary).mode, 0o755)
                else:
                    with zipfile.ZipFile(result) as bundle:
                        self.assertEqual(bundle.namelist(), [binary])
                        self.assertEqual(bundle.read(binary), (source / binary).read_bytes())
                        self.assertEqual(bundle.getinfo(binary).external_attr >> 16 & 0o777, 0o755)

    def test_package_refuses_unknown_platform_and_missing_binary(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            with self.assertRaises(ValueError):
                package("../other", root, root / "dist")
            with self.assertRaises(FileNotFoundError):
                package("Linux", root, root / "dist")

    def test_ci_requires_latest_matching_push_to_succeed(self):
        good = dict(id=1, head_sha="a" * 40, event="push", status="completed", conclusion="success")
        require_ci([good], "a" * 40, every_platform_passed)
        # A run started by hand for the commit counts the same as a push run.
        require_ci([dict(good, event="workflow_dispatch")], "a" * 40, every_platform_passed)
        for runs in [[], [dict(good, head_sha="b" * 40)], [dict(good, event="pull_request")],
                     [dict(good, conclusion="failure")], [good, dict(good, id=2, conclusion="cancelled")]]:
            with self.subTest(runs=runs), self.assertRaises(ValueError):
                require_ci(runs, "a" * 40, every_platform_passed)

    def test_ci_run_started_by_hand_for_one_platform_does_not_count(self):
        """A run limited to one platform succeeds with the other two never run, so the
        release is refused, naming the platforms it lacks, even after an older full run."""
        full = dict(id=1, head_sha="a" * 40, event="push", status="completed", conclusion="success")
        narrowed = dict(full, id=2, event="workflow_dispatch")
        jobs = {1: every_platform_passed(1),
                2: [dict(name="check (windows-latest)", conclusion="success"),
                    dict(name="stable", conclusion="success")]}
        with self.assertRaises(ValueError) as refused:
            require_ci([full, narrowed], "a" * 40, jobs.__getitem__)
        self.assertIn("check (ubuntu-latest), check (macos-latest)", str(refused.exception))
        self.assertNotIn("windows", str(refused.exception))
        # A platform job that was skipped, or that has no conclusion, has not passed.
        for conclusion in ["skipped", None]:
            with self.subTest(conclusion=conclusion), self.assertRaises(ValueError):
                partial = every_platform_passed(1)
                partial[2] = dict(partial[2], conclusion=conclusion)
                require_ci([full], "a" * 40, lambda run_id: partial)

    def test_ci_still_running_is_pending_not_refused(self):
        """A release published minutes after its merge finds push CI in progress; that is a
        wait, not a refusal, and the latest run decides even when an older one passed."""
        good = dict(id=1, head_sha="a" * 40, event="push", status="completed", conclusion="success")
        for runs in [[dict(good, status="in_progress", conclusion=None)],
                     [dict(good, status="queued", conclusion=None)],
                     [good, dict(good, id=2, status="in_progress", conclusion=None)]]:
            with self.subTest(runs=runs), self.assertRaises(PendingCI):
                require_ci(runs, "a" * 40, every_platform_passed)

    def test_wait_for_ci_polls_until_the_run_completes_and_gives_up_at_the_deadline(self):
        pending = dict(id=1, head_sha="a" * 40, event="push", status="in_progress", conclusion=None)
        passed = dict(pending, status="completed", conclusion="success")
        failed = dict(pending, status="completed", conclusion="failure")
        clock = [0]
        naps = []

        def sleep(seconds):
            naps.append(seconds)
            clock[0] += seconds

        pages = iter([[pending], [pending], [passed]])
        wait_for_ci(lambda: next(pages), "a" * 40, every_platform_passed, sleep=sleep, now=lambda: clock[0],
                    timeout=600)
        self.assertEqual(len(naps), 2)
        self.assertTrue(all(0 < nap <= 60 for nap in naps))

        pages = iter([[pending], [failed]])
        with self.assertRaises(ValueError):
            wait_for_ci(lambda: next(pages), "a" * 40, every_platform_passed, sleep=sleep, now=lambda: clock[0],
                        timeout=600)

        clock[0] = 0
        naps.clear()
        with self.assertRaises(ValueError):
            wait_for_ci(lambda: [pending], "a" * 40, every_platform_passed, sleep=sleep, now=lambda: clock[0],
                        timeout=120)
        self.assertLessEqual(sum(naps), 120 + 60)
        self.assertGreater(len(naps), 0)


WORKFLOWS = Path(__file__).resolve().parents[1] / "workflows"

# An action named by a full commit, with the version it was taken from in a comment.
PINNED_ACTION = re.compile(r"[\w.-]+/[\w./-]+@[0-9a-f]{40} # v\d+(\.\d+)*")


def actions_not_named_by_commit(workflow):
    """The actions a workflow uses, other than GitHub's own under actions/, that it names
    by a tag, a branch or a short commit, or by a full commit with no version beside it."""
    used = [line.split("uses:", 1)[1].strip() for line in workflow.splitlines() if re.match(r"\s*(- )?uses:", line)]
    return [action for action in used if not action.startswith("actions/") and not PINNED_ACTION.fullmatch(action)]


def checkouts_that_keep_the_token(workflow):
    """The checkout steps of a workflow that do not set persist-credentials: false."""
    steps = re.split(r"(?m)^\s*- ", workflow)
    return [step.splitlines()[0] for step in steps if step.startswith("uses: actions/checkout@")
            and not re.search(r"(?m)^\s+persist-credentials: false\s*$", step)]


class WorkflowTests(unittest.TestCase):
    def test_workflows_name_every_outside_action_by_its_full_commit(self):
        """A tag can be moved to other code, and a release trusts what the CI jobs report."""
        for workflow in sorted(WORKFLOWS.glob("*.yml")):
            with self.subTest(workflow=workflow.name):
                self.assertEqual(actions_not_named_by_commit(workflow.read_text(encoding="utf-8")), [])
        commit = "0123456789abcdef0123456789abcdef01234567"
        refused = ["example/tool@v2", "example/tool@main", f"example/tool@{commit[:12]} # v2.0.0",
                   f"example/tool@{commit}"]
        accepted = [f"example/tool@{commit} # v2.0.0", "actions/checkout@v7"]
        text = "".join(f"      - uses: {action}\n" for action in refused + accepted)
        self.assertEqual(actions_not_named_by_commit(text), refused)

    def test_workflow_checkouts_do_not_leave_the_token_for_later_steps(self):
        """No workflow here pushes with git, so no checkout has a reason to keep the token
        in .git/config, where every later step and build script could read it."""
        for workflow in sorted(WORKFLOWS.glob("*.yml")):
            with self.subTest(workflow=workflow.name):
                self.assertEqual(checkouts_that_keep_the_token(workflow.read_text(encoding="utf-8")), [])
        kept = "    steps:\n      - uses: actions/checkout@v7\n      - run: cargo build\n"
        self.assertEqual(checkouts_that_keep_the_token(kept), ["uses: actions/checkout@v7"])
        allowed = "      - uses: actions/checkout@v7\n        with:\n          persist-credentials: true\n"
        self.assertEqual(checkouts_that_keep_the_token(allowed), ["uses: actions/checkout@v7"])
        dropped = "      - uses: actions/checkout@v7\n        with:\n          persist-credentials: false\n"
        self.assertEqual(checkouts_that_keep_the_token(dropped), [])


if __name__ == "__main__":
    unittest.main()
