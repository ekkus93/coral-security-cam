#!/usr/bin/env python3
"""Tests that scripts/test-full-disk.sh never starts its test, which fills the
disk, unless the small disk is there: python3 tools/test_full_disk_guard.py"""
import os, shutil, subprocess, tempfile, unittest

SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), '../scripts/test-full-disk.sh')
MOUNT = shutil.which('mount')

class Guard(unittest.TestCase):
    def run_it(self, mount, prepare=lambda d: None):
        """Runs a copy with a stand-in for cargo that only notes its arguments and what it is handed."""
        with tempfile.TemporaryDirectory() as d:
            d = os.path.realpath(d)
            os.makedirs(f'{d}/scripts'); os.makedirs(f'{d}/bin')
            prepare(d)
            shutil.copy(SCRIPT, f'{d}/scripts/')
            cargo = f'''echo "$@" >> {d}/calls
                if [[ "$*" == *works_on_a_full_disk* ]]; then
                    printf '%s\\n' "$SMALL_DISK" "$(readlink "/proc/self/fd/$SMALL_DISK_FD")" "$(findmnt -nro SOURCE -M "$SMALL_DISK")" "$SMALL_DISK_TOKEN" > {d}/handoff
                fi'''
            for name, text in (('cargo', cargo), ('mount', mount)):
                with open(f'{d}/bin/{name}', 'w') as f: f.write(f'#!/bin/bash\n{text}\n')
                os.chmod(f'{d}/bin/{name}', 0o755)
            r = subprocess.run(['bash', f'{d}/scripts/test-full-disk.sh'], env=dict(os.environ, PATH=f'{d}/bin:{os.environ["PATH"]}'), capture_output=True, text=True)
            with open(f'{d}/calls') as f: calls = f.read()
            self.assertEqual(os.listdir(f'{d}/tmp'), [], 'tidied up')
            self.handoff = None
            if os.path.exists(f'{d}/handoff'):
                with open(f'{d}/handoff') as f: self.handoff = f.read().splitlines()
            self.stderr = r.stderr
            return r.returncode, 'works_on_a_full_disk' in calls

    def test_hands_over_the_new_disk(self):
        tokens = set()
        for _ in range(2):
            self.assertEqual(self.run_it(f'exec {MOUNT} "$@"'), (0, True), self.stderr)
            path, opened, source, token = self.handoff
            self.assertEqual((opened, source), (path, f'small-{token}'))
            self.assertRegex(token, '^[0-9a-f]{32}$')
            tokens.add(token)
        self.assertEqual(len(tokens), 2, 'a new one each time')

    def test_refuses_anything_else(self):
        # the last two arguments: the name of the mount and where it goes
        new = f'{MOUNT} -t tmpfs -o mode=700,noatime'
        for mount in ('exit 1', 'exit 0', f'exec {new},size=4m "${{@: -2}}"', f'exec {new} "${{@: -2}}"', f'exec {MOUNT} --bind /usr "${{@: -1}}"',
                      # used before, seen by others, or only a part of the right one
                      f'{MOUNT} "$@" && touch "${{@: -1}}/file"', f'{MOUNT} "$@" && {MOUNT} --make-shared "${{@: -1}}"',
                      f'{MOUNT} "$@" && mkdir "${{@: -1}}/in" && {MOUNT} --bind "${{@: -1}}/in" "${{@: -1}}"'):
            code, started = self.run_it(mount)
            self.assertTrue(code != 0 and not started, mount)

    def test_refuses_a_link_on_the_way(self):
        def linked(d):
            os.mkdir(f'{d}/elsewhere'); os.symlink('elsewhere', f'{d}/tmp')
        code, started = self.run_it(f'exec {MOUNT} "$@"', linked)
        self.assertTrue(code != 0 and not started)
        self.assertIn('a link on the way', self.stderr)

if __name__ == '__main__': unittest.main()
