from contextlib import closing
import fcntl
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

SCRIPT = Path(__file__).resolve().parent / 'package/scripts/upgrade.py'
with patch.object(sys, 'path', [str(SCRIPT.parent), *sys.path]):
    import upgrade
    from backup import hook


class UpgradeTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.base = Path(temp.name)
        self.root = self.base / 'production state'
        self.var = self.base / 'var'
        self.var.mkdir()
        for name in hook.CONFIGS:
            (self.var / name).write_text(name + '\n')
        (self.var / 'server-overrides').write_text('KEEPS_ROOT={}\n'.format(self.root))
        self.backups = self.root / 'backups'
        (self.root / 'db').mkdir(parents=True)
        for index, name in enumerate(hook.DATABASES):
            with closing(sqlite3.connect(self.root / name)) as db:
                db.executescript("PRAGMA user_version={}; CREATE TABLE data(value); "
                                 "INSERT INTO data VALUES ('original')".format(index + 1))
        self.lock = self.root / 'db/keeps.lock'
        self.launch = self.base / 'target/bin/launch-probe'
        self.launch.parent.mkdir(parents=True)
        self.launch.write_text(
            '#!' + sys.executable + '\n'
            'import fcntl, sys\n'
            'assert sys.argv[1:] == ["migrate"]\n'
            'with open({!r}, "a") as lock:\n'
            '    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)\n'.format(str(self.lock))
        )
        self.launch.chmod(0o755)
        self.env = dict(os.environ, SYNOPKG_PKGVAR=str(self.var),
                        SYNOPKG_PKGDEST=str(self.launch.parent.parent),
                        SYNOPKG_OLD_PKGVER='0.1.0-0084', SYNOPKG_PKGVER='0.1.0-0199')

    def invoke(self, *args, success=True):
        result = subprocess.run([sys.executable, str(SCRIPT), *args],
                                env=self.env, capture_output=True, text=True)
        if success:
            self.assertEqual(result.returncode, 0, result.stderr)
        else:
            self.assertNotEqual(result.returncode, 0)
        return result

    def upgrade_backup(self):
        self.invoke('postupgrade')
        backup, = self.backups.glob('upgrade-*')
        self.assertRegex(backup.name, r'^upgrade-\d{8}T\d{6}Z-0\.1\.0-0084-to-0\.1\.0-0199$')
        return backup

    def update_rows(self):
        for name in hook.DATABASES:
            with closing(sqlite3.connect(self.root / name)) as db:
                db.executescript("UPDATE data SET value='after-upgrade'")

    def assert_rows(self, root, value):
        for name in hook.DATABASES:
            with closing(sqlite3.connect(root / name)) as db:
                self.assertEqual(db.execute('SELECT value FROM data').fetchall(), [(value,)])

    def test_hyper_backup_can_import_upgrade_backup(self):
        backup = self.upgrade_backup()
        self.update_rows()
        (self.var / 'access-token').write_text('replacement')
        with patch.object(hook, 'VAR', self.var), patch.object(hook, 'require_stopped') as check:
            hook.import_state(backup)
        check.assert_called_once_with()
        self.assert_rows(self.root, 'original')
        self.assertEqual((self.var / 'access-token').read_text(), 'access-token\n')

    def test_upgrade_backup_excludes_maintenance_and_restore_keeps_it(self):
        (self.root / 'maintenance').mkdir()
        (self.root / 'maintenance/log.jsonl').write_text('live')
        backup = self.upgrade_backup()
        self.assertFalse((backup / 'keeps/maintenance').exists())
        with closing(sqlite3.connect(self.root / hook.DATABASES[1])) as db:
            db.execute('PRAGMA user_version=3')
        self.invoke('restore', str(backup))
        self.assert_rows(self.root, 'original')
        self.assertEqual((self.root / 'maintenance/log.jsonl').read_text(), 'live')

    def test_prune_only_old_upgrade_directories(self):
        self.backups.mkdir()
        old = ['upgrade-2000010{}T000000Z-0.1.0-0001-to-0.1.0-0002'.format(day)
               for day in range(1, 6)]
        for name in old + ['restore-before-history', 'manual']:
            (self.backups / name).mkdir()
        (self.backups / 'upgrade-before-schema26-413c588').mkdir()
        (self.backups / 'upgrade-0000-file').write_text('keep')
        (self.backups / 'upgrade-0000-link').symlink_to('manual', target_is_directory=True)
        self.invoke('postupgrade')
        newest, = self.backups.glob('upgrade-*-to-0.1.0-0199')
        self.assertEqual({p.name for p in self.backups.iterdir()},
                         {newest.name, *old[-2:], 'restore-before-history', 'manual',
                          'upgrade-before-schema26-413c588', 'upgrade-0000-file', 'upgrade-0000-link'})

    def test_busy_lock_rejects_upgrade_and_restore_before_writes(self):
        with self.lock.open('a') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            for args in [('postupgrade',), ('restore', str(self.backups / 'absent'))]:
                result = self.invoke(*args, success=False)
                self.assertIn('service is still running', result.stderr)
                self.assertFalse(self.backups.exists())

    def test_invalid_backup_removes_partial(self):
        (self.var / 'access-token').unlink()
        result = self.invoke('postupgrade', success=False)
        self.assertIn('missing required state', result.stderr)
        self.assertEqual(list(self.backups.iterdir()), [])

    def test_stale_partial_directories_removed_under_lock_before_backup(self):
        self.backups.mkdir()
        stale = self.backups / '.upgrade-old.partial'
        stale.mkdir()
        (stale / 'unfinished').write_text('partial backup')
        (self.backups / '.manual.partial').mkdir()
        (self.backups / '.upgrade-file.partial').touch()
        (self.backups / '.upgrade-link.partial').symlink_to('.manual.partial', target_is_directory=True)
        with self.lock.open('a') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.invoke('postupgrade', success=False)
            self.assertTrue(stale.exists())
        (self.var / 'access-token').unlink()
        self.assertIn('missing required state', self.invoke('postupgrade', success=False).stderr)
        self.assertEqual({p.name for p in self.backups.iterdir()},
                         {'.manual.partial', '.upgrade-file.partial', '.upgrade-link.partial'})

    def test_same_version_reinstall_migrates_without_new_backup(self):
        original = self.upgrade_backup()
        self.env['SYNOPKG_OLD_PKGVER'] = self.env['SYNOPKG_PKGVER']
        with self.launch.open('a') as script:
            script.write("print('migrate completed')\n")
        result = self.invoke('postupgrade')
        self.assertIn('skipping upgrade backup', result.stdout)
        self.assertIn('migrate completed', result.stdout)
        self.assertEqual(list(self.backups.iterdir()), [original])

    def test_migrate_failure_reports_stderr_and_preserves_backup(self):
        self.launch.write_text('#!/bin/sh\necho "migration failed" >&2\nexit 13\n')
        result = self.invoke('postupgrade', success=False)
        self.assertIn('migration failed', result.stderr)
        backup, = self.backups.iterdir()
        hook.validate_backup(backup)

    def test_missing_database_skips_backup_and_migration(self):
        (self.root / hook.DATABASES[0]).unlink()
        self.launch.unlink()
        self.assertEqual(self.invoke('state-root').stdout.strip(), str(self.root))
        self.assertIn('skipping', self.invoke('postupgrade').stdout)
        self.assertFalse(self.backups.exists())
        self.assertFalse(self.lock.exists())

    def test_restore_checks_both_schemas_and_keeps_new_data_when_equal(self):
        backup = self.upgrade_backup()
        self.update_rows()
        result = self.invoke('restore', str(backup))
        self.assertIn('schema 未变，不恢复', result.stdout)
        self.assert_rows(self.root, 'after-upgrade')
        self.assertEqual(list(self.backups.iterdir()), [backup])
        with closing(sqlite3.connect(self.root / hook.DATABASES[1])) as db:
            db.execute('PRAGMA user_version=3')
        inode = self.lock.stat().st_ino
        self.invoke('restore', str(backup))
        self.assertEqual(self.lock.stat().st_ino, inode)
        self.assertEqual(hook.validate_db(self.root / hook.DATABASES[1]), 2)
        self.assert_rows(self.root, 'original')
        saved, = self.backups.glob('restore-before-*')
        self.assert_rows(saved, 'after-upgrade')

    def test_root_schema_read_honors_wal_and_preserves_sidecar_ownership(self):
        path = self.root / hook.DATABASES[0]
        with closing(sqlite3.connect(path)) as db:
            db.execute('PRAGMA journal_mode=WAL')
            db.execute('PRAGMA user_version=19')
            with patch.object(upgrade.os, 'geteuid', return_value=0), \
                    patch.object(hook, 'inherit_owner', wraps=hook.inherit_owner) as inherit:
                self.assertEqual(upgrade.schema_signature(path), (19, [('table', 'data', 'CREATE TABLE data(value)')]))
                for suffix in ('-wal', '-shm'):
                    inherit.assert_any_call(Path(str(path) + suffix), path)

    def test_changed_jobs_table_restored_with_unchanged_user_version(self):
        backup = self.upgrade_backup()
        jobs = self.root / 'db/jobs.sqlite'
        with closing(sqlite3.connect(jobs)) as db:
            db.execute('ALTER TABLE data ADD COLUMN tracking TEXT')
            self.assertEqual(db.execute('PRAGMA user_version').fetchone()[0], 2)
        self.invoke('restore', str(backup))
        saved, = self.backups.glob('restore-before-*')
        for path, expected in [(jobs, ['value']), (saved / 'db/jobs.sqlite', ['value', 'tracking'])]:
            with closing(sqlite3.connect(path)) as db:
                self.assertEqual([row[1] for row in db.execute('PRAGMA table_info(data)')], expected)


if __name__ == '__main__':
    unittest.main()
