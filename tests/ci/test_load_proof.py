"""The load proof of changed tests: scripts/ci/load_proof.py. No cargo build happens here."""
import contextlib
import importlib.util
import io
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / 'scripts/ci/load_proof.py'
spec = importlib.util.spec_from_file_location('load_proof', SCRIPT)
lp = importlib.util.module_from_spec(spec)
spec.loader.exec_module(lp)

LIB = '''\
#[cfg(test)]
mod tests {
    fn helper() -> u32 {
        1
    }

    #[test]
    fn neighbour() {
        assert_eq!(helper(), 1);
    }

    #[test]
    fn body() {
        assert_eq!(1, 1);
    }

    #[test]
    fn attribute() {
        panic!();
    }

    #[test]
    fn deletion() {
        let a = 1;
        let b = 2;
        assert!(a > 0);
    }

    #[ignore]
    #[test]
    fn unignored() {}

    mod outer {
        mod inner {
            #[test]
            fn nested() {
                assert!(true);
            }
        }
    }
}
'''

AREA = '''\
#[test]
fn in_string() {
    let a = "}";
    let b = r#"a "quoted" }"#;
    let c = ('}', '\\'', b'{'); /* } /* } */ } */
    assert!(a < b);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untouched() {}
'''

NEW_TEST = '''
    #[test]
    fn added() {}
}
'''


class Pick(unittest.TestCase):
    def test_1_pick_names_the_changed_tests_in_diff_order(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            env = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1')

            def git(*args):
                subprocess.run(['git', *args], cwd=repo, env=env, check=True, capture_output=True)

            def write(path, text):
                (repo / path).parent.mkdir(parents=True, exist_ok=True)
                (repo / path).write_text(text)

            write('Cargo.toml', '[workspace]\nmembers = ["crates/*"]\n')
            write('crates/demo/Cargo.toml', '[package]\nname = "demo"\n')
            write('crates/demo/src/lib.rs', LIB)
            write('crates/demo/tests/area/main.rs', 'mod part;\n')
            write('crates/demo/tests/area/part.rs', AREA)
            git('init', '-q')
            git('config', 'user.name', 'Test')
            git('config', 'user.email', 'test@example.invalid')
            git('add', '.')
            git('commit', '-qm', 'base')
            git('branch', 'base')

            lib = LIB
            for before, after in (
                    ('        1\n    }', '        2 - 1\n    }'),
                    ('assert_eq!(1, 1);', 'assert_eq!(2, 2);'),
                    ('#[test]\n    fn attribute', '#[test]\n    #[should_panic]\n    fn attribute'),
                    ('        let b = 2;\n', ''),
                    ('    #[ignore]\n', ''),
                    ('assert!(true);', 'assert!(!false);'),
                    ('    }\n}\n', '    }\n' + NEW_TEST)):
                self.assertEqual(lib.count(before), 1, before)
                lib = lib.replace(before, after)
            write('crates/demo/src/lib.rs', lib)
            write('crates/demo/tests/area/part.rs', AREA.replace('a < b', 'a != b'))
            git('commit', '-qam', 'change')

            got = subprocess.run([sys.executable, str(SCRIPT), 'pick', '--base', 'base'], cwd=repo,
                                 env=env, check=True, capture_output=True, text=True)
            self.assertEqual(got.stdout.splitlines(), [
                'demo lib tests::body',
                'demo lib tests::attribute',
                'demo lib tests::deletion',
                'demo lib tests::unignored',
                'demo lib tests::outer::inner::nested',
                'demo lib tests::added',
                'demo test:area part::in_string',
            ])
            self.assertEqual(got.stderr.splitlines(), [
                'note: crates/demo/src/lib.rs: changed test code outside a test function is not '
                'proven (lines 4)'])


# The fake test binary. The behaviour of a test comes from the start of its name.
BINARY = '''#!/bin/sh
case "$*" in
    "--list --format terse") sed 's/$/: test/' "$FAKE/names"; exit 0 ;;
    "--list --format terse --ignored") exit 0 ;;
    "--exact --skip "*) exec sleep 3600 ;;
esac
ran=1
echo "$2" >> "$FAKE/started"
case "$2" in
    # Not mkdir: some mkdir programs let two callers win.
    miss*) if (set -C; : > "$FAKE/missed") 2>/dev/null; then echo "boom in one copy"; exit 101; fi ;;
    zero*) ran=0 ;;
    hang*) echo $$ >> "$FAKE/pids"; : > "$FAKE/hung"; exec sleep 3600 ;;
esac
echo "test result: ok. $ran passed; 0 failed; 0 ignored"
'''

CARGO = '''#!/bin/sh
if [ -e "$FAKE/hang-build" ]; then : > "$FAKE/hung"; exec sleep 3600; fi
cat "$FAKE/artifact.json"
'''


class Run(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.fake = pathlib.Path(tmp.name)
        for name, text in (('binary', BINARY), ('cargo', CARGO)):
            (self.fake / name).write_text(text)
            (self.fake / name).chmod(0o755)
        (self.fake / 'artifact.json').write_text(json.dumps({
            'reason': 'compiler-artifact', 'manifest_path': str(self.fake / 'Cargo.toml'),
            'target': {'kind': ['lib'], 'name': 'demo'}, 'profile': {'test': True},
            'executable': str(self.fake / 'binary')}) + '\n')

    def started(self):
        """How many copies have started."""
        log = self.fake / 'started'
        return len(log.read_text().splitlines()) if log.exists() else 0

    def run_picks(self, names, jump=0, refused=(0,), on_read=None):
        """(exit status, output). The clock jumps `jump` seconds once something hangs.

        `refused` is the count of refused tasks at each read, the last one for all later reads, or
        None when it cannot be read. A round reads it before and after. `self.reads` holds the copies
        started at each read."""
        (self.fake / 'names').write_text(''.join(n + '\n' for n in names))
        out = io.StringIO()

        def clock():
            return time.monotonic() + (jump if (self.fake / 'hung').exists() else 0)

        self.reads = []

        def task_limit():
            n = len(self.reads)
            self.reads.append(self.started())
            if on_read:
                on_read(n)
            return None if refused is None else (refused[min(n, len(refused) - 1)], '256')

        env = {'CARGO': str(self.fake / 'cargo'), 'FAKE': str(self.fake)}
        with mock.patch.dict(os.environ, env), mock.patch.object(lp, 'clock', clock), \
                mock.patch.object(lp, 'task_limit', task_limit), \
                contextlib.chdir(self.fake), contextlib.redirect_stdout(out):
            status = lp.main(['run', '\n'.join('demo lib ' + n for n in names)])
        return status, out.getvalue()

    def assert_copies_are_gone(self):
        pids = (self.fake / 'pids').read_text().split()
        self.assertTrue(pids)
        for pid in pids:
            with self.assertRaises(ProcessLookupError):
                os.kill(int(pid), 0)

    def test_2_the_31st_test_is_not_proven(self):
        status, out = self.run_picks(['ok_%02d' % n for n in range(31)])
        self.assertEqual(status, 0, out)
        self.assertIn('proven demo lib ok_29 20 of 20', out)
        self.assertIn('not proven demo lib ok_30: over the cap of 30 tests', out)
        self.assertIn('load proof: 30 proven, 0 missed, 1 not proven', out)

    def test_3_the_test_time_cap_cuts_and_leaves_out(self):
        status, out = self.run_picks(['hang_a', 'ok_b'], jump=1000)
        self.assertEqual(status, 0, out)
        self.assertIn('not proven demo lib hang_a: cut by the cap of 900 s of test time', out)
        self.assertIn('not proven demo lib ok_b: the cap of 900 s of test time', out)
        self.assertIn('load proof: 0 proven, 0 missed, 2 not proven', out)
        self.assert_copies_are_gone()

    def test_3_the_command_cap_cuts_and_leaves_out(self):
        status, out = self.run_picks(['hang_a', 'ok_b'], jump=2000)
        self.assertEqual(status, 0, out)
        self.assertIn('not proven demo lib hang_a: cut by the cap of 1200 s for the whole', out)
        self.assertIn('not proven demo lib ok_b: the cap of 1200 s for the whole command', out)
        self.assert_copies_are_gone()

    def test_3_the_command_cap_stops_a_build(self):
        (self.fake / 'hang-build').touch()
        status, out = self.run_picks(['ok_a'], jump=2000)
        self.assertEqual(status, 0, out)
        self.assertIn('not proven demo lib ok_a: the cap of 1200 s for the whole command', out)

    def test_4_one_miss_in_20_fails_and_names_the_test(self):
        status, out = self.run_picks(['miss_a', 'ok_b'])
        self.assertEqual(status, 1, out)
        self.assertIn('MISSED demo lib miss_a 19 of 20', out)
        self.assertIn('boom in one copy', out)
        self.assertIn('proven demo lib ok_b 20 of 20', out)
        self.assertIn('load proof: 1 proven, 1 missed, 0 not proven', out)

    def test_4_20_passes_of_20_succeed(self):
        status, out = self.run_picks(['ok_a'])
        self.assertEqual(status, 0, out)
        self.assertIn('proven demo lib ok_a 20 of 20', out)
        self.assertIn('no other test in its binary', out)

    def test_5_exit_0_with_0_passed_is_not_a_pass(self):
        status, out = self.run_picks(['zero_a'])
        self.assertEqual(status, 1, out)
        self.assertIn('MISSED demo lib zero_a 0 of 20', out)

    def test_6a_a_void_round_then_3_of_3_is_proven(self):
        status, out = self.run_picks(['miss_a'], refused=(0, 4))
        self.assertEqual(status, 0, out)
        self.assertRegex(out, r'(?m)^proven demo lib miss_a 3 of 3 .*; the first round of 20 copies '
                              r'was void \(refused tasks: 4, task limit: 256\)$')
        for absent in ('20 of 20', '19 of 20', 'MISSED', 'boom in one copy'):
            self.assertNotIn(absent, out)
        self.assertEqual(self.reads, [0, 20, 20, 23])

    def test_6b_two_void_rounds_are_not_proven(self):
        status, out = self.run_picks(['ok_a'], refused=(0, 4, 4, 7))
        self.assertEqual(status, 0, out)
        self.assertIn('not proven demo lib ok_a: the round of 3 copies was void too '
                      '(refused tasks: 3, task limit: 256); the first round of 20 copies was void '
                      '(refused tasks: 4, task limit: 256)', out)
        self.assertIn('load proof: 0 proven, 0 missed, 1 not proven', out)
        self.assertEqual(self.reads, [0, 20, 20, 23])

    def test_6c_a_void_round_then_2_of_3_is_a_miss(self):
        def let_one_copy_miss_again(n):
            if n == 2:
                (self.fake / 'missed').unlink()

        status, out = self.run_picks(['miss_a'], refused=(0, 4), on_read=let_one_copy_miss_again)
        self.assertEqual(status, 1, out)
        self.assertRegex(out, r'(?m)^MISSED demo lib miss_a 2 of 3 .*the first round of 20 copies '
                              r'was void \(refused tasks: 4, task limit: 256\)$')
        self.assertIn('boom in one copy', out)
        self.assertNotIn('of 20 (', out)

    def test_6d_a_miss_with_no_rise_stays_a_miss(self):
        status, out = self.run_picks(['miss_a'], refused=(5,))
        self.assertEqual(status, 1, out)
        self.assertIn('MISSED demo lib miss_a 19 of 20', out)
        self.assertNotIn('void', out)
        self.assertEqual(self.reads, [0, 20])
        self.assertEqual(self.started(), 20)

    def test_6e_a_void_round_of_20_passes_is_still_void(self):
        status, out = self.run_picks(['ok_a'], refused=(0, 1))
        self.assertEqual(status, 0, out)
        self.assertIn('proven demo lib ok_a 3 of 3', out)
        self.assertNotIn('20 of 20', out)
        self.assertEqual(self.started(), 23)

    def test_6f_a_cap_that_cuts_a_void_round_leaves_no_second_round(self):
        status, out = self.run_picks(['hang_a'], jump=1000, refused=(0, 4))
        self.assertEqual(status, 0, out)
        self.assertIn('not proven demo lib hang_a: cut by the cap of 900 s of test time', out)
        self.assertIn('the round of 20 copies was void (refused tasks: 4, task limit: 256)', out)
        self.assertEqual(len(self.reads), 2)
        self.assert_copies_are_gone()

    def test_6f_no_time_after_a_void_round_leaves_no_second_round(self):
        def use_up_the_time(n):
            if n == 1:
                (self.fake / 'hung').touch()

        status, out = self.run_picks(['miss_a'], jump=2000, refused=(0, 4), on_read=use_up_the_time)
        self.assertEqual(status, 0, out)
        self.assertIn('not proven demo lib miss_a: the cap of 1200 s for the whole command leaves no '
                      'second round, the round of 20 copies was void '
                      '(refused tasks: 4, task limit: 256)', out)
        self.assertNotIn('MISSED', out)
        self.assertEqual(self.reads, [0, 20])
        self.assertEqual(self.started(), 20)

    def test_6g_a_count_that_cannot_be_read_is_told_once(self):
        status, out = self.run_picks(['miss_a', 'ok_b'], refused=None)
        self.assertEqual(status, 1, out)
        self.assertEqual(out.count('a miss can also come from a task limit'), 1, out)
        self.assertIn('MISSED demo lib miss_a 19 of 20', out)
        self.assertIn('proven demo lib ok_b 20 of 20', out)

    def test_6h_a_refused_process_of_the_run_voids_the_round(self):
        real, rounds = lp.under_load, []

        def under_load(*args):
            rounds.append(args[-1])
            if len(rounds) == 1:
                raise BlockingIOError('fork refused')
            return real(*args)

        with mock.patch.object(lp, 'under_load', under_load):
            status, out = self.run_picks(['ok_a'], refused=(0, 1))
        self.assertEqual(status, 0, out)
        self.assertIn('proven demo lib ok_a 3 of 3', out)
        self.assertEqual(rounds, [20, 3])


if __name__ == '__main__':
    unittest.main()
