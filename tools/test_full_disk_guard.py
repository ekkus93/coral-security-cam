#!/usr/bin/env python3
"""Tests that scripts/test-full-disk.sh never starts its test, which fills the
disk, unless the small disk is there: python3 tools/test_full_disk_guard.py"""
import os, shutil, subprocess, tempfile, unittest

SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), '../scripts/test-full-disk.sh')
MOUNT = shutil.which('mount')

class Guard(unittest.TestCase):
    def run_it(self, mount):
        """Runs a copy with a stand-in for cargo that only notes its arguments."""
        with tempfile.TemporaryDirectory() as d:
            os.makedirs(f'{d}/scripts'); os.makedirs(f'{d}/bin')
            shutil.copy(SCRIPT, f'{d}/scripts/')
            for name, text in (('cargo', f'echo "$@" >> {d}/calls'), ('mount', mount)):
                with open(f'{d}/bin/{name}', 'w') as f: f.write(f'#!/bin/bash\n{text}\n')
                os.chmod(f'{d}/bin/{name}', 0o755)
            r = subprocess.run(['bash', f'{d}/scripts/test-full-disk.sh'], env=dict(os.environ, PATH=f'{d}/bin:{os.environ["PATH"]}'), capture_output=True, text=True)
            with open(f'{d}/calls') as f: calls = f.read()
            self.assertEqual(os.listdir(f'{d}/tmp'), [], 'tidied up')
            return r.returncode, 'works_on_a_full_disk' in calls

    def test_starts_on_the_small_disk(self):
        self.assertEqual(self.run_it(f'exec {MOUNT} "$@"'), (0, True))

    def test_refuses_anything_else(self):
        for mount in ('exit 1', 'exit 0', f'exec {MOUNT} -t tmpfs -o size=4m small "${{@: -1}}"', f'exec {MOUNT} -t tmpfs small "${{@: -1}}"', f'exec {MOUNT} --bind /usr "${{@: -1}}"',
                      # used before, seen by others, or only a part of the right one
                      f'{MOUNT} "$@" && touch "${{@: -1}}/file"', f'{MOUNT} "$@" && {MOUNT} --make-shared "${{@: -1}}"',
                      f'{MOUNT} "$@" && mkdir "${{@: -1}}/in" && {MOUNT} --bind "${{@: -1}}/in" "${{@: -1}}"'):
            code, started = self.run_it(mount)
            self.assertTrue(code != 0 and not started, mount)

if __name__ == '__main__': unittest.main()
