#!/usr/bin/env python3
"""Tests that scripts/test-full-disk.sh starts its test, which fills a disk, only
in a new namespace, and fails if it didn't run: python3 tools/test_full_disk_guard.py"""
import os, shutil, subprocess, tempfile, unittest

SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), '../scripts/test-full-disk.sh')
NAMESPACES = ('user', 'mnt')
TEST = 'test --locked --lib -- --ignored --exact pipeline::tests::works_on_a_full_disk'
PASSED = 'echo "test result: ok. 1 passed; 0 failed; 0 ignored;"'

class Guard(unittest.TestCase):
    def run_it(self, test=PASSED, unshare=None, env={}):
        """Runs a copy with a stand-in for cargo, which notes its arguments and namespaces and
        does `test` in place of the test. `unshare` stands in for that command; '' removes it."""
        with tempfile.TemporaryDirectory() as d:
            os.makedirs(f'{d}/scripts'); os.makedirs(f'{d}/bin')
            shutil.copy(SCRIPT, f'{d}/scripts/')
            # nothing else is on the PATH, so that unshare can be missing
            for name in ('bash', 'dirname', 'grep', 'readlink', 'true', 'unshare'):
                if name != 'unshare' or unshare is None: os.symlink(shutil.which(name), f'{d}/bin/{name}')
            cargo = f'''echo "$(readlink /proc/self/ns/user) $(readlink /proc/self/ns/mnt) $*" >> {d}/calls
                if [[ "$*" != *--no-run* ]]; then {test}; fi'''
            for name, text in (('cargo', cargo), ('unshare', unshare)):
                if not text: continue
                with open(f'{d}/bin/{name}', 'w') as f: f.write(f'#!/bin/bash\n{text}\n')
                os.chmod(f'{d}/bin/{name}', 0o755)
            r = subprocess.run([shutil.which('bash'), f'{d}/scripts/test-full-disk.sh'], env=dict(os.environ, **env, PATH=f'{d}/bin'), capture_output=True, text=True)
            with open(f'{d}/calls') as f: calls = [line.split(maxsplit=2) for line in f.read().splitlines()]
        self.assertEqual(calls[0][2], 'test --locked --lib --no-run')
        outside = [os.readlink(f'/proc/self/ns/{n}') for n in NAMESPACES]
        for *inside, args in calls[1:]:
            self.assertEqual(args, TEST)
            for new, old in zip(inside, outside): self.assertNotEqual(new, old, 'not in a new namespace')
        self.stderr = r.stderr
        return r.returncode, len(calls) - 1

    def test_runs_in_a_new_namespace(self):
        self.assertEqual(self.run_it(), (0, 1), self.stderr)

    def test_takes_nothing_from_the_environment(self):
        with tempfile.TemporaryDirectory() as d:
            env = dict(SMALL_DISK=d, SMALL_DISK_FD='1', SMALL_DISK_TOKEN='0' * 32, namespace='env', disk=d, out=PASSED)
            self.assertEqual(self.run_it(env=env), (0, 1), self.stderr)
            self.assertEqual(self.run_it(test='true', env=env), (1, 1), self.stderr)
            self.assertEqual(os.listdir(d), [])

    def test_needs_unshare(self):
        # missing, failing, or doing nothing
        for unshare in ('', 'exit 1', 'exit 0'):
            code, started = self.run_it(unshare=unshare)
            self.assertTrue(code != 0 and started == 0, unshare)
        self.run_it(unshare='exit 1')
        self.assertIn('unprivileged user namespaces', self.stderr)

    def test_fails_unless_the_test_passed(self):
        # no test of that name, left out, or failed
        none = 'echo "test result: ok. 0 passed; 0 failed; 0 ignored;"'
        for test in (none, none.replace('0 ignored', '1 ignored'), 'true', f'{PASSED}; exit 101'):
            code, started = self.run_it(test=test)
            self.assertTrue(code != 0 and started == 1, test)

if __name__ == '__main__': unittest.main()
