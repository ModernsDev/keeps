import hashlib
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import call, patch

import release


class ReleaseTests(unittest.TestCase):
    def test_main_requires_merged_pr_final_approval_and_exact_push_ci(self):
        main = "main-sha"
        pull = {"number": 1, "base": {"ref": "main"}, "merged_at": "now",
                "merge_commit_sha": main, "head": {"sha": "pr-sha"}}
        approval = {"user": {"login": "hechuan9"}, "state": "APPROVED", "commit_id": "pr-sha"}
        ci_run = {"id": 2, "head_sha": main, "head_branch": "main", "event": "push",
                  "conclusion": "success", "head_repository": {"full_name": release.REPO}}
        responses = {
            "git/ref/heads/main": {"object": {"sha": main}},
            f"commits/{main}/pulls?per_page=100": [pull],
            "pulls/1/reviews?per_page=100": [approval],
            f"actions/workflows/ci.yml/runs?branch=main&head_sha={main}&event=push&status=success":
                {"workflow_runs": [ci_run]},
        }
        with patch.object(release, "api", side_effect=lambda path, timeout=None: responses[path]):
            release.require_approved_main(main)
            with self.assertRaisesRegex(ValueError, "not the current origin/main"):
                release.require_approved_main("pr-sha")
            pull["merged_at"] = None
            with self.assertRaisesRegex(ValueError, "merged PR"):
                release.require_approved_main(main)
            pull["merged_at"] = "now"
            approval["commit_id"] = "older-pr-sha"
            with self.assertRaisesRegex(ValueError, "final revision"):
                release.require_approved_main(main)
            approval["commit_id"] = "pr-sha"
            ci_run["head_sha"] = "older-main"
            with self.assertRaisesRegex(ValueError, "No successful ci.yml"):
                release.require_approved_main(main)

    def test_release_run_watches_new_dispatch_for_requested_revision(self):
        run = {"id": 23, "head_sha": "main", "head_branch": "main", "event": "workflow_dispatch",
               "conclusion": None, "head_repository": {"full_name": release.REPO}}
        existing = dict(run, id=21, conclusion="failure")
        unrelated = dict(run, id=99, head_sha="other")
        responses = [[], [existing], [existing, unrelated], [existing, unrelated, run]]
        with patch.object(release, "api", side_effect=[{"workflow_runs": r} for r in responses]), \
                patch.object(release, "run") as commands, patch.object(release.time, "sleep"):
            self.assertEqual(release.release_run("main"), 23)
        self.assertEqual(commands.call_args_list, [
            call(["gh", "workflow", "run", "release-nas.yml", "--repo", release.REPO, "--ref", "main"]),
            call(["gh", "run", "watch", "23", "--repo", release.REPO, "--exit-status"]),
        ])
        with patch.object(release, "api", return_value={"workflow_runs": [dict(run, conclusion="success")]}), \
                patch.object(release, "run") as commands:
            self.assertEqual(release.release_run("main"), 23)
            commands.assert_not_called()

    def test_dispatch_discovery_times_out(self):
        with patch.object(release, "api", return_value={"workflow_runs": []}), \
                patch.object(release, "run") as commands, patch.object(release.time, "sleep"), \
                patch.object(release.time, "monotonic", side_effect=[0, 1, 200]):
            with self.assertRaisesRegex(RuntimeError, "Timed out.*workflow_dispatch"):
                release.release_run("main")
        self.assertEqual(commands.call_count, 1)


SPK = "KeepsNativeProbe.spk"
RELEASES = "/volume2/@appdata/KeepsNativeProbe/releases"
SCRIPTS = "/var/packages/KeepsNativeProbe/scripts"
TARGET = "/var/packages/KeepsNativeProbe/target"
PASSWORD = "test $'password'"
REVISION = "a" * 40
VERSION = "0.1.0-0198"
OLD = "0.1.0-0197"
OLDEST = "0.1.0-0196"
LOCAL_RUN = subprocess.run


class DeploymentTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        volume = self.root / "volume"
        volume.mkdir()
        (self.root / "homes").symlink_to(volume, target_is_directory=True)
        self.releases = self.root / "homes/releases"
        self.releases.mkdir()
        self.state = self.root / "state with spaces"
        (self.state / "backups").mkdir(parents=True)
        self.spk = b"test SPK"
        self.revision = REVISION
        self.digest = hashlib.sha256(self.spk).hexdigest()
        self.events = []
        self.downloads = []
        self.copied = []
        self.installed = OLD
        self.running = True
        self.health = '{"status":"ok"}'
        self.addCleanup(patch.stopall)
        patch.dict(os.environ, CODEX_SSH_PASSWORD=PASSWORD).start()
        self.main = patch.object(release, "main_revision", return_value=REVISION).start()
        self.approval = patch.object(release, "require_approved_main").start()
        patch.object(release, "release_run", return_value=12).start()
        self.process = patch.object(release.subprocess, "run", side_effect=self.run_command).start()

    def seed_release(self, version, link):
        directory = self.releases / version
        directory.mkdir()
        (directory / "version").write_text(version + "\n")
        (directory / SPK).write_bytes(self.spk)
        (directory / "SHA256SUMS").write_text(f"{self.digest}  {SPK}\n")
        (directory / "source-revision").write_text("b" * 40 + "\n")
        (self.releases / link).symlink_to(version)

    def remap(self, arg):
        return arg.replace(RELEASES, str(self.releases))

    def run_command(self, argv, **kwargs):
        self.assertNotIn(PASSWORD, str(argv))
        self.assertNotIn("CODEX_SSH_PASSWORD", kwargs["env"])
        self.assertTrue(kwargs["check"])
        stdin = kwargs.get("input")
        output = ""
        if argv[:3] == ["gh", "run", "download"]:
            self.assertEqual(argv[3], "12")
            self.assertIn("keeps-nas-spk-" + REVISION, argv)
            artifact = Path(argv[argv.index("--dir") + 1])
            artifact.mkdir(exist_ok=True)
            (artifact / SPK).write_bytes(self.spk)
            (artifact / "source-revision").write_text(self.revision + "\n")
            (artifact / "SHA256SUMS").write_text(f"{self.digest}  {SPK}\n")
            (artifact / "version").write_text(VERSION + "\n")
            self.downloads.append(artifact)
        elif argv[:4] == ["codex-secret", "copy", "to", "chuan-nas"]:
            self.assertIsNone(stdin)
            self.assertEqual(len(argv), 6)
            local, remote = argv[4:]
            self.assertEqual(remote, f"{RELEASES}/{VERSION}/{Path(local).name}")
            shutil.copyfile(local, self.remap(remote))
            self.copied.append(Path(local).name)
        elif argv[:4] == ["codex-secret", "ssh", "chuan-nas", "--"]:
            self.assertEqual(len(argv), 5)
            command = shlex.split(argv[4])
            self.assertEqual(argv[4], shlex.join(command))
            sudo = command[0] == "sudo"
            if sudo:
                self.assertEqual(command[:4], ["sudo", "-S", "-p", ""])
                self.assertEqual(stdin, PASSWORD + "\n")
                command = command[4:]
            else:
                self.assertIsNone(stdin)
            output = self.nas_command(command, sudo)
        elif argv[0] == "curl":
            self.assertIsNone(stdin)
            self.assertIn("https://keeps.hechuannas.synology.me/healthz", argv)
            self.events.append("healthz")
            output = self.health
        else:
            self.fail(f"unexpected command {argv}")
        return subprocess.CompletedProcess(argv, 0, stdout=output, stderr="")

    def nas_command(self, command, sudo):
        if command[0].endswith("synopkg"):
            self.assertEqual(command[0], "/usr/syno/bin/synopkg")
            action, value = command[1:]
            self.events.append(action)
            self.assertEqual(sudo, action != "version")
            if action == "install":
                installed = Path(self.remap(value))
                self.assertEqual(installed.name, SPK)
                self.assertTrue(installed.is_file())
                self.installed = (installed.parent / "version").read_text().strip()
            else:
                self.assertEqual(value, "KeepsNativeProbe")
            if action == "stop":
                self.running = False
            elif action == "start":
                self.running = True
            elif action == "status":
                if self.running:
                    return '{"status":"running"}'
                raise subprocess.CalledProcessError(17, command, output='{"status":"stop"}')
            return self.installed if action == "version" else ""
        if command[:2] == ["cat", TARGET + "/source-revision"]:
            self.events.append("source-revision")
            return (self.releases / self.installed / "source-revision").read_text()
        if len(command) >= 3 and command[1] == SCRIPTS + "/upgrade.py":
            self.assertTrue(sudo)
            self.assertEqual(command[0], "/usr/bin/python3")
            self.events.append(command[2])
            if command[2] == "state-root":
                return str(self.state)
            self.assertEqual(command[2:], ["restore", str(self.latest_backup)])
            return ""
        translated = [self.remap(arg) for arg in command]
        if Path(command[0]).name == "sh" and command[1] == "-c":
            LOCAL_RUN(["sh", "-n"], input=command[2], text=True, check=True)
            if "sha256sum -c SHA256SUMS" in command[2]:
                self.events.append("verify")
        elif Path(command[0]).name == "python3":
            self.events.append("publish")
            translated[0] = sys.executable
        else:
            self.assertIn(command[0], ["install", "id", "mkdir", "rmdir", "cat", "readlink", "test"])
            self.assertEqual(sudo, command[0] == "install")
        return LOCAL_RUN(translated, cwd=self.root, check=True, capture_output=True, text=True).stdout

    def test_deploy_does_not_publish_a_stale_or_modified_package(self):
        self.approval.side_effect = release.require_current_main
        self.main.side_effect = [REVISION, REVISION, "new-main-sha"]
        with self.assertRaisesRegex(ValueError, "not the current origin/main"):
            release.deploy()
        self.main.side_effect = None
        self.digest = "invalid"
        with self.assertRaisesRegex(ValueError, "SPK checksum"):
            release.deploy()
        self.digest = hashlib.sha256(self.spk).hexdigest()
        self.revision = "older-main"
        with self.assertRaisesRegex(ValueError, "source revision"):
            release.deploy()
        self.assertEqual(self.copied, [])
        self.assertEqual(list(self.releases.iterdir()), [])
        self.assertTrue(all(not path.exists() for path in self.downloads))

    def test_deploy_installs_verified_package_and_rotates_links(self):
        self.seed_release(OLD, "current")
        self.seed_release(OLDEST, "previous")
        (self.releases / "other").mkdir()
        release.deploy()
        self.assertEqual(self.approval.call_args_list, [call(REVISION)] * 3)
        self.assertCountEqual(self.copied, [SPK, "SHA256SUMS", "source-revision", "version"])
        self.assertTrue(all(not path.exists() for path in self.downloads))
        self.assertEqual((self.releases / "current").resolve(strict=True), (self.releases / VERSION).resolve())
        self.assertEqual((self.releases / "previous").resolve(strict=True), (self.releases / OLD).resolve())
        self.assertEqual((self.releases / VERSION / SPK).read_bytes(), self.spk)
        self.assertFalse((self.releases / OLDEST).exists())
        self.assertTrue((self.releases / "other").is_dir())
        self.assertEqual(self.events, ["version", "verify", "stop", "install", "version", "source-revision",
                                       "status", "start", "healthz", "publish"])

    def test_deploy_checks_approval_after_remote_checksum_before_stop(self):
        self.seed_release(OLD, "current")
        self.approval.side_effect = [None, None, ValueError("main changed")]
        with self.assertRaisesRegex(ValueError, "main changed"):
            release.deploy()
        self.assertEqual(self.events, ["version", "verify"])
        self.assertTrue(self.running)
        self.assertEqual((self.releases / "current").readlink(), Path(OLD))

    def test_rollback_restores_latest_matching_backup_and_swaps_links(self):
        self.seed_release(VERSION, "current")
        self.seed_release(OLD, "previous")
        backups = self.state / "backups"
        for stamp in ["20261209T000000Z", "20261210T000000Z"]:
            self.latest_backup = backups / f"upgrade-{stamp}-{OLD}-to-{VERSION}"
            self.latest_backup.mkdir()
        (backups / f"upgrade-20261211T000000Z-{VERSION}-to-{OLD}").mkdir()
        (backups / f"upgrade-20261212T000000Z-{OLDEST}-to-{VERSION}").mkdir()
        (backups / f"upgrade-20261213T000000Z-{VERSION}-to-{VERSION}").mkdir()
        self.installed = VERSION
        release.rollback()
        self.assertEqual((self.releases / "current").resolve(strict=True), (self.releases / OLD).resolve())
        self.assertEqual((self.releases / "previous").resolve(strict=True), (self.releases / VERSION).resolve())
        self.assertEqual(self.events[:7], ["version", "verify", "stop", "state-root", "restore", "install", "version"])
        self.assertEqual(self.events[7:], ["source-revision", "status", "start", "healthz", "publish"])
        self.assertEqual(self.installed, OLD)

    def test_failed_health_check_preserves_release_links(self):
        self.seed_release(OLD, "current")
        self.seed_release(OLDEST, "previous")
        self.health = '{"status":"starting"}'
        with patch.object(release.time, "monotonic", side_effect=[0, 899, 900, 900]), \
                patch.object(release.time, "sleep"), self.assertRaisesRegex(RuntimeError, "15 minutes.*starting"):
            release.deploy()
        self.assertEqual(self.installed, VERSION)
        self.assertEqual((self.releases / "current").resolve(), (self.releases / OLD).resolve())
        self.assertEqual((self.releases / "previous").resolve(), (self.releases / OLDEST).resolve())
        self.assertEqual(self.events[-2:], ["start", "healthz"])
        self.events.clear()
        self.health = '{"status":"ok"}'
        self.running = False
        release.deploy()
        self.assertEqual(self.events, ["version", "verify", "source-revision", "status", "start", "healthz", "publish"])
        self.assertEqual((self.releases / "current").readlink(), Path(VERSION))
        self.assertEqual((self.releases / "previous").readlink(), Path(OLD))
        self.events.clear()
        self.copied.clear()
        release.deploy()
        self.assertEqual(self.events, ["version", "verify", "source-revision", "status", "healthz", "publish"])
        self.assertEqual(self.copied, [])
        self.assertEqual((self.releases / "previous").readlink(), Path(OLD))

    def test_pending_release_rejects_concurrent_deploy_and_rollback(self):
        lock = self.releases / ".release-in-progress"
        lock.mkdir()
        for action in (release.deploy, release.rollback):
            with self.subTest(command=action.__name__), self.assertRaisesRegex(RuntimeError, ".release-in-progress"):
                action()
        self.assertTrue(lock.is_dir())
        self.assertEqual(self.copied, [])
        self.assertEqual(self.events, [])

    def test_retained_release_with_different_revision_refuses_upload(self):
        self.seed_release(VERSION, "previous")
        with self.assertRaisesRegex(ValueError, "source-revision"):
            release.deploy()
        self.assertEqual(self.copied, [])
        self.assertEqual(self.events, ["version"])
        self.assertEqual((self.releases / "previous/source-revision").read_text().strip(), "b" * 40)

    def test_unpublished_install_rolls_back_to_current_and_keeps_links(self):
        self.seed_release(VERSION, "current")
        self.seed_release(OLD, "previous")
        for installed in ["0.1.0-0199", OLD]:
            with self.subTest(installed=installed):
                self.installed = installed
                self.events.clear()
                self.latest_backup = self.state / "backups" / f"upgrade-20261210T000000Z-{VERSION}-to-{installed}"
                self.latest_backup.mkdir()
                (self.state / "backups" / f"upgrade-20261211T000000Z-{OLDEST}-to-{installed}").mkdir()
                release.rollback()
                self.assertEqual(self.events, ["version", "verify", "stop", "state-root", "restore", "install",
                                               "version", "source-revision", "status", "start", "healthz"])
                self.assertEqual(self.installed, VERSION)
                self.assertEqual((self.releases / "current").readlink(), Path(VERSION))
                self.assertEqual((self.releases / "previous").readlink(), Path(OLD))

    def test_rollback_requires_previous_and_matching_backup(self):
        self.installed = VERSION
        with self.assertRaisesRegex(RuntimeError, "Missing release link: .*/current"):
            release.rollback()
        self.assertEqual(self.events, [])
        self.seed_release(VERSION, "current")
        with self.assertRaisesRegex(RuntimeError, "Missing release link: .*/previous"):
            release.rollback()
        self.assertEqual(self.events, ["version"])
        self.events.clear()
        self.seed_release(OLD, "previous")
        with self.assertRaisesRegex(RuntimeError, "No upgrade backup"):
            release.rollback()
        self.assertEqual(self.events, ["version", "verify", "stop", "state-root"])

    def test_command_failure_reports_output_and_redacts_password(self):
        self.process.side_effect = subprocess.CalledProcessError(
            17, [], output="command output", stderr=f"command failed with {PASSWORD}")
        with self.assertRaises(RuntimeError) as caught:
            release.ssh("synopkg", "stop", "KeepsNativeProbe", sudo=True)
        for part in ["synopkg", "stop", "KeepsNativeProbe", "17", "command output", "command failed"]:
            self.assertIn(part, str(caught.exception))
        self.assertNotIn(PASSWORD, str(caught.exception))

    def test_password_required_before_any_command(self):
        del os.environ["CODEX_SSH_PASSWORD"]
        for action in (release.deploy, release.rollback):
            with self.subTest(command=action.__name__), self.assertRaisesRegex(
                    ValueError, "codex-secret run chuan-nas -- python3 deploy/spk/release.py"):
                action()
        self.process.assert_not_called()
        self.main.assert_not_called()
