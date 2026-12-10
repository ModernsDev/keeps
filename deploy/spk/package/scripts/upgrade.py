import argparse
from contextlib import closing, contextmanager
from datetime import datetime, timezone
import fcntl
import os
import re
from pathlib import Path
import shutil
import sqlite3
import subprocess
import tempfile

from backup import hook

UPGRADE_BACKUP = re.compile(r'upgrade-\d{8}T\d{6}Z-.+-to-.+')


@contextmanager
def stopped(root):
    with (root / 'db/keeps.lock').open('a') as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as error:
            raise RuntimeError('Keeps service is still running or state is in use') from error
        if os.geteuid() == 0 and os.fstat(lock.fileno()).st_uid == 0:
            owner = hook.VAR.stat()
            os.fchown(lock.fileno(), owner.st_uid, owner.st_gid)
        yield


def backup_before_upgrade(root):
    backups = root / 'backups'
    backups.mkdir(exist_ok=True)
    stamp = datetime.now(timezone.utc).strftime('%Y%m%dT%H%M%SZ')
    name = 'upgrade-{}-{}-to-{}'.format(
        stamp, os.environ['SYNOPKG_OLD_PKGVER'], os.environ['SYNOPKG_PKGVER'])
    partial = Path(tempfile.mkdtemp(prefix='.' + name + '-', suffix='.partial', dir=backups))
    try:
        hook.write_export(partial, root, maintenance=False)
        hook.validate_backup(partial)
        partial.rename(backups / name)
    finally:
        if partial.exists():
            shutil.rmtree(partial)
    print('Upgrade backup saved at ' + str(backups / name), flush=True)
    versions = sorted(p for p in backups.iterdir()
                      if UPGRADE_BACKUP.fullmatch(p.name) and not p.is_symlink() and p.is_dir())
    for previous in versions[:-3]:
        shutil.rmtree(previous)


def postupgrade():
    root = hook.state_root()
    if not (root / hook.DATABASES[0]).exists():
        print('No control_plane.sqlite at {}; skipping backup and migration'.format(root / 'db'))
        return
    with stopped(root):
        for partial in (root / 'backups').glob('.upgrade-*.partial'):
            if not partial.is_symlink() and partial.is_dir():
                shutil.rmtree(partial)
        if os.environ['SYNOPKG_OLD_PKGVER'] == os.environ['SYNOPKG_PKGVER']:
            print('Same version reinstall; skipping upgrade backup', flush=True)
        else:
            backup_before_upgrade(root)
    subprocess.run([str(Path(os.environ['SYNOPKG_PKGDEST']) / 'bin/launch-probe'), 'migrate'],
                   check=True)


def schema_signature(path):
    try:
        with closing(sqlite3.connect(path.absolute().as_uri() + '?mode=ro', uri=True)) as db:
            version = db.execute('PRAGMA user_version').fetchone()[0]
            objects = db.execute('SELECT type, name, sql FROM sqlite_master ORDER BY type, name, sql').fetchall()
            return version, objects
    finally:
        # Even a read-only connection can create WAL sidecars under sudo.
        if os.geteuid() == 0:
            for suffix in ('-wal', '-shm'):
                sidecar = Path(str(path) + suffix)
                if sidecar.exists():
                    hook.inherit_owner(sidecar, path)


def restore(backup):
    root = hook.state_root()
    with stopped(root):
        if all(schema_signature(root / name) == schema_signature(backup / 'keeps' / name)
               for name in hook.DATABASES):
            print('schema 未变，不恢复')
            return
        hook.import_state(backup, locked_root=root)


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(dest='command', required=True)
    commands.add_parser('postupgrade')
    commands.add_parser('state-root')
    commands.add_parser('restore').add_argument('backup', type=Path)
    args = parser.parse_args()
    if args.command == 'postupgrade':
        postupgrade()
    elif args.command == 'restore':
        restore(args.backup)
    else:
        print(hook.state_root())


if __name__ == '__main__':
    main()
