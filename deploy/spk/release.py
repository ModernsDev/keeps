#!/usr/bin/env python3

import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import tempfile
import time

REPO = "ModernsDev/keeps"
NAS = "chuan-nas"
RELEASES = "/volume2/@appdata/KeepsNativeProbe/releases"
PACKAGE_ID = "KeepsNativeProbe"
PACKAGE = PACKAGE_ID + ".spk"
INSTALLED = "/var/packages/" + PACKAGE_ID
UPGRADE = INSTALLED + "/scripts/upgrade.py"
SYNOPKG = "/usr/syno/bin/synopkg"
HEALTHZ = "https://keeps.hechuannas.synology.me/healthz"
VERSION = r"[0-9]+\.[0-9]+\.[0-9]+-[0-9]{4}"

VERIFY_SUM = 'cd "$1" && sha256sum -c SHA256SUMS'
PREPARE_UPLOAD = '''
set -eu
cd "$1"
if [ -L current ] && [ "$2" != "$3" ]; then
    current=$(cat current/version)
    [ "$current" = "$3" ] || { echo "current is $current but DSM has $3" >&2; exit 1; }
fi
if [ -d "$2" ] && { [ "$2" -ef current ] || [ "$2" -ef previous ]; }; then
    echo retained
else
    mkdir -p "$2"
fi
'''
LINK_VERSION = '''
set -eu
[ -L "$1" ] || { echo "Missing release link: $1" >&2; exit 1; }
cat "$1/version"
'''
LATEST_BACKUP = '''
set -eu
export LC_ALL=C
latest=
for path in "$1"/backups/upgrade-*-"$2"-to-"$3"; do
    if [ -d "$path" ] && [ ! -L "$path" ]; then latest=$path; fi
done
[ -n "$latest" ] || { echo "No upgrade backup for $2 to $3 under $1/backups" >&2; exit 1; }
printf '%s\n' "$latest"
'''

# os.replace replaces the link itself even when its target is a directory.
PUBLISH = '''
import os, re, shutil, sys, tempfile
from pathlib import Path
root, version, pattern = sys.argv[1:]
root = Path(root).resolve()
current, previous = root / "current", root / "previous"
old = os.readlink(current) if current.is_symlink() else None
with tempfile.TemporaryDirectory(dir=root) as staging:
    def point(link, target):
        staged = Path(staging) / link.name
        staged.symlink_to(target)
        os.replace(staged, link)
    if old and (root / old).resolve() != (root / version).resolve():
        point(previous, old)
    point(current, version)
keep = {current.resolve(), previous.resolve()}
for path in root.iterdir():
    if (re.fullmatch(pattern, path.name) and not path.is_symlink()
            and path.is_dir() and path not in keep):
        shutil.rmtree(path)
'''


def run(argv, stdin=None, timeout=None, allowed_codes=()):
    env = os.environ.copy()
    secret = env.pop("CODEX_SSH_PASSWORD", None)
    try:
        return subprocess.run(argv, check=True, capture_output=True, text=True,
                              input=stdin, env=env, timeout=timeout).stdout.strip()
    except subprocess.CalledProcessError as error:
        if error.returncode in allowed_codes:
            return error.stdout.strip()
        message = f"{shlex.join(argv)} exited {error.returncode}\n{error.stdout or ''}\n{error.stderr or ''}"
    except subprocess.TimeoutExpired as error:
        output = (error.stdout or b"") + (error.stderr or b"")
        message = f"{shlex.join(argv)} timed out after {timeout:g}s\n{output.decode(errors='replace')}"
    raise RuntimeError(message.replace(secret, "[redacted]") if secret else message) from None


def ssh(*argv, sudo=False, allowed_codes=()):
    stdin = None
    if sudo:
        argv = ["sudo", "-S", "-p", "", *argv]
        stdin = password() + "\n"
    return run(["codex-secret", "ssh", NAS, "--", shlex.join(argv)], stdin, allowed_codes=allowed_codes)


def password():
    value = os.environ.get("CODEX_SSH_PASSWORD")
    if not value:
        raise ValueError("Run with codex-secret run chuan-nas -- python3 deploy/spk/release.py deploy or rollback")
    return value


@contextmanager
def release_lock():
    ssh("install", "-d", "-m", "750", "-o", ssh("id", "-un"), RELEASES, sudo=True)
    lock = RELEASES + "/.release-in-progress"
    ssh("mkdir", lock)
    try:
        yield
    finally:
        ssh("rmdir", lock)


def api(path, timeout=None):
    return json.loads(run(["gh", "api", "--hostname", "github.com", f"repos/{REPO}/{path}"], timeout=timeout))


def main_revision():
    return api("git/ref/heads/main")["object"]["sha"]


def require_current_main(revision):
    if main_revision() != revision:
        raise ValueError(f"{revision} is not the current origin/main commit")


def require_approved_main(revision):
    require_current_main(revision)
    pulls = api(f"commits/{revision}/pulls?per_page=100")
    for pull in pulls:
        if pull["base"]["ref"] == "main" and pull["merged_at"] and pull["merge_commit_sha"] == revision:
            reviews = api(f"pulls/{pull['number']}/reviews?per_page=100")
            decisive = [review for review in reviews
                        if review["user"]["login"] == "hechuan9" and review["state"] != "COMMENTED"]
            if (decisive and decisive[-1]["state"] == "APPROVED"
                    and decisive[-1]["commit_id"] == pull["head"]["sha"]):
                break
    else:
        raise ValueError("origin/main must come from a merged PR approved by hechuan9 on its final revision")
    successful_run("ci.yml", revision, "push")


def workflow_runs(workflow, revision, event, successful=False, timeout=None):
    query = f"branch=main&head_sha={revision}&event={event}"
    if successful:
        query += "&status=success"
    runs = api(f"actions/workflows/{workflow}/runs?{query}", timeout=timeout)["workflow_runs"]
    return [item["id"] for item in runs
            if item["head_sha"] == revision and item["head_branch"] == "main"
            and item["event"] == event and item["head_repository"]["full_name"] == REPO
            and (not successful or item["conclusion"] == "success")]


def successful_run(workflow, revision, event):
    runs = workflow_runs(workflow, revision, event, successful=True)
    if runs:
        return max(runs)
    raise ValueError(f"No successful {workflow} {event} run for origin/main at {revision}")


def release_run(revision):
    workflow = ("release-nas.yml", revision, "workflow_dispatch")
    completed = workflow_runs(*workflow, successful=True)
    if completed:
        return max(completed)
    last_id = max(workflow_runs(*workflow), default=0)
    run(["gh", "workflow", "run", workflow[0], "--repo", REPO, "--ref", "main"])
    deadline = time.monotonic() + 120
    while (remaining := deadline - time.monotonic()) > 0:
        latest = max(workflow_runs(*workflow, timeout=remaining), default=0)
        if latest > last_id:
            run(["gh", "run", "watch", str(latest), "--repo", REPO, "--exit-status"])
            return latest
        time.sleep(min(3, remaining))
    raise RuntimeError(f"Timed out waiting for a new {workflow[0]} workflow_dispatch run at {revision}")


def checked_version(value):
    if not re.fullmatch(VERSION, value):
        raise ValueError(f"Invalid release version: {value!r}")
    return value


def download(artifact, revision, run_id):
    run(["gh", "run", "download", str(run_id), "--repo", "github.com/" + REPO,
         "--name", f"keeps-nas-spk-{revision}", "--dir", str(artifact)])
    if (artifact / "source-revision").read_text().strip() != revision:
        raise ValueError("SPK source revision does not match origin/main")
    with (artifact / PACKAGE).open("rb") as file:
        digest = hashlib.file_digest(file, "sha256").hexdigest()
    if (artifact / "SHA256SUMS").read_text().strip() != f"{digest}  {PACKAGE}":
        raise ValueError("SPK checksum does not match the release artifact")
    return checked_version((artifact / "version").read_text().strip())


def expect_remote(expected, *argv):
    actual = ssh(*argv)
    if actual != expected:
        raise ValueError(f"{shlex.join(argv)} returned {actual!r}, expected {expected!r}")


def wait_healthy():
    deadline = time.monotonic() + 900
    last = "no response"
    while (remaining := deadline - time.monotonic()) > 0:
        try:
            last = run(["curl", "--fail", "--silent", "--show-error", "--max-time",
                        str(min(15, remaining)), HEALTHZ])
            body = json.loads(last)
            if isinstance(body, dict) and body.get("status") == "ok":
                return
        except RuntimeError as error:
            last = str(error)
        except json.JSONDecodeError:
            pass
        time.sleep(min(5, max(0, deadline - time.monotonic())))
    raise RuntimeError(f"Timed out after 15 minutes polling {HEALTHZ}: {last}")


def install(version):
    ssh(SYNOPKG, "install", f"{RELEASES}/{version}/{PACKAGE}", sudo=True)
    expect_remote(version, SYNOPKG, "version", PACKAGE_ID)


def start_and_wait(revision):
    expect_remote(revision, "cat", INSTALLED + "/target/source-revision")
    # DSM status returns 17 for a stopped package.
    status = json.loads(ssh(SYNOPKG, "status", PACKAGE_ID, sudo=True, allowed_codes=(17,)))
    if status.get("status") != "running":
        ssh(SYNOPKG, "start", PACKAGE_ID, sudo=True)
    wait_healthy()


def publish(version):
    ssh("/usr/bin/python3", "-c", PUBLISH, RELEASES, version, VERSION)


def deploy():
    password()
    revision = main_revision()
    require_approved_main(revision)
    run_id = release_run(revision)
    with tempfile.TemporaryDirectory() as temporary:
        artifact = Path(temporary) / "artifact"
        version = download(artifact, revision, run_id)
        require_approved_main(revision)
        with release_lock():
            remote = f"{RELEASES}/{version}"
            installed = ssh(SYNOPKG, "version", PACKAGE_ID)
            if ssh("sh", "-c", PREPARE_UPLOAD, "sh", RELEASES, version, installed) == "retained":
                for name in ("SHA256SUMS", "source-revision", "version"):
                    expect_remote((artifact / name).read_text().strip(), "cat", f"{remote}/{name}")
            else:
                for name in (PACKAGE, "SHA256SUMS", "source-revision", "version"):
                    run(["codex-secret", "copy", "to", NAS, str(artifact / name), f"{remote}/{name}"])
            ssh("sh", "-c", VERIFY_SUM, "sh", remote)
            require_approved_main(revision)
            if installed != version:
                ssh(SYNOPKG, "stop", PACKAGE_ID, sudo=True)
                install(version)
            start_and_wait(revision)
            publish(version)
    print(f"Deployed {version} ({revision})")


def rollback():
    password()
    with release_lock():
        current = checked_version(ssh("sh", "-c", LINK_VERSION, "sh", RELEASES + "/current"))
        installed = ssh(SYNOPKG, "version", PACKAGE_ID)
        target = current
        if installed == current:
            target = checked_version(ssh("sh", "-c", LINK_VERSION, "sh", RELEASES + "/previous"))
        remote = f"{RELEASES}/{target}"
        ssh("sh", "-c", VERIFY_SUM, "sh", remote)
        revision = ssh("cat", remote + "/source-revision")
        ssh(SYNOPKG, "stop", PACKAGE_ID, sudo=True)
        root = ssh("/usr/bin/python3", UPGRADE, "state-root", sudo=True)
        backup = ssh("sh", "-c", LATEST_BACKUP, "sh", root, target, installed, sudo=True)
        ssh("/usr/bin/python3", UPGRADE, "restore", backup, sudo=True)
        install(target)
        start_and_wait(revision)
        if installed == current:
            publish(target)
    print(f"Rolled back {installed} to {target}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("check").add_argument("revision")
    commands.add_parser("deploy")
    commands.add_parser("rollback")
    args = parser.parse_args()
    try:
        if args.command == "check":
            require_approved_main(args.revision)
        elif args.command == "deploy":
            deploy()
        else:
            rollback()
    except (OSError, RuntimeError, ValueError) as error:
        parser.exit(1, f"{error}\n")
