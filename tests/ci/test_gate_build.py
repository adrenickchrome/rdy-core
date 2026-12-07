"""The gate's clean-target launch (scripts/ci/gate_build.py).

Every gate launch builds in a new, empty target directory that the launch creates itself: no compiled
output survives from an earlier run, so no mtime, size or Cargo freshness bit can make an old binary
pass for the current source. The tests build a small real Cargo fixture; they never mock Cargo to show
that the new source runs. The control-flow cases use a stand-in `cargo` and `rustc` on PATH.

The helper has no bootstrap build: the optional shared-graph cut is not selected, so its on-path case is
inapplicable and only the off path is pinned here.
"""
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

import yaml  # test-only, hash-pinned in tests/ci/requirements-release-producers.txt

ROOT = Path(__file__).resolve().parents[2]
HELPER = ROOT / 'scripts/ci/gate_build.py'
WORKFLOWS = ROOT / '.github/workflows'
WINDOWS = os.name == 'nt'
EXE = '.exe' if WINDOWS else ''

# The variables that would move the build's outputs, wrap the compiler or change the gate profile.
LEAKS = ('CARGO_TARGET_DIR', 'CARGO_BUILD_TARGET_DIR', 'CARGO_BUILD_TARGET', 'RUSTC_WRAPPER',
         'RUSTC_WORKSPACE_WRAPPER', 'CARGO_BUILD_RUSTC_WRAPPER', 'CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER')


def load_helper():
    spec = importlib.util.spec_from_file_location('gate_build', HELPER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def clean_env(**extra):
    """This process's environment without anything that points Cargo at another target or wrapper.
    The release gate runs these tests under its own CARGO_TARGET_DIR."""
    env = {k: v for k, v in os.environ.items()
           if k not in LEAKS and not k.startswith(('CARGO_PROFILE_GATE_', 'CARGO_PROFILE_RELEASE_'))}
    env.update(extra)
    return env


def git(cwd, *args):
    env = clean_env(GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL=os.devnull)
    return subprocess.run(['git', '-c', 'user.name=gate', '-c', 'user.email=gate@example.invalid',
                           '-c', 'commit.gpgsign=false', '-c', 'core.autocrlf=false'] + list(args),
                          cwd=cwd, env=env, check=True, capture_output=True, text=True).stdout.strip()


def toolchain_channel():
    match = re.search(r'^channel = "([^"]+)"$', (ROOT / 'rust-toolchain.toml').read_text(), re.M)
    assert match, 'rust-toolchain.toml names no channel'
    return match.group(1)


FIXTURE_MANIFEST = '''[package]
name = "gate-fixture"
version = "0.1.0"
edition = "2021"
publish = false

[[bin]]
name = "qa-gate"
path = "src/main.rs"

[workspace]

[profile.gate]
inherits = "dev"
'''

# One line holds the behaviour; "old" and "new" have the same length, so the file's size does not change.
FIXTURE_MAIN = '''const BEHAVIOR: &str = "%s";

fn main() {
    let exe = std::env::current_exe().expect("current exe");
    println!("behavior={BEHAVIOR}");
    println!("exe={}", exe.display());
    if let Ok(marker) = std::env::var("GATE_FIXTURE_MARKER") {
        std::fs::write(marker, BEHAVIOR).expect("write the marker");
    }
}
'''


def make_fixture(root, behavior='old'):
    """A committed Cargo package whose `cargo qa` alias runs its normal `qa-gate` executable in the
    gate profile, as the repository's alias does. Its toolchain is the repository's channel."""
    work = Path(root) / 'work'
    (work / 'src').mkdir(parents=True)
    (work / '.cargo').mkdir()
    (work / 'Cargo.toml').write_text(FIXTURE_MANIFEST)
    (work / '.cargo/config.toml').write_text('[alias]\nqa = "run --profile gate --bin qa-gate --"\n')
    (work / 'rust-toolchain.toml').write_text('[toolchain]\nchannel = "%s"\nprofile = "minimal"\n'
                                              % toolchain_channel())
    (work / '.gitignore').write_text('/target\n')
    (work / 'src/main.rs').write_text(FIXTURE_MAIN % behavior)
    git(work, 'init', '-q')
    subprocess.run(['cargo', 'generate-lockfile', '--offline'], cwd=work, env=clean_env(),
                   check=True, capture_output=True)
    git(work, 'add', '-A')
    git(work, 'commit', '-q', '-m', behavior)
    return work


def run_helper(cwd, args, env):
    return subprocess.run([sys.executable, '-B', str(HELPER)] + list(args), cwd=cwd, env=env,
                          capture_output=True, text=True)


def listing(path):
    """Every file under `path` with its size and mtime: proof that nothing wrote there."""
    found = {}
    for dirpath, _, files in os.walk(path):
        for name in files:
            full = os.path.join(dirpath, name)
            st = os.lstat(full)
            found[os.path.relpath(full, path)] = (st.st_size, st.st_mtime_ns)
    return found


def launches(receipt):
    return json.loads(Path(receipt).read_text())['launches']


FAKE_TOOL = r'''import json, os, sys
log = os.environ['FAKE_LOG']
args = sys.argv[1:]
with open(log, 'a') as f:
    f.write(json.dumps({'tool': os.environ['FAKE_TOOL'], 'args': args,
                        'target': os.environ.get('CARGO_TARGET_DIR'),
                        'wrapper': os.environ.get('RUSTC_WRAPPER'),
                        'workspace_wrapper': os.environ.get('RUSTC_WORKSPACE_WRAPPER')}) + '\n')
if os.environ['FAKE_TOOL'] == 'rustc':
    print('rustc 0.0.0-fake\nbinary: rustc\nhost: fake-host-triple\nrelease: 0.0.0')
    sys.exit(0)
if args[:1] == ['-V']:
    print('cargo 0.0.0-fake')
    sys.exit(0)
if args[:1] == ['metadata']:
    target = os.environ.get('FAKE_METADATA_TARGET') or os.environ.get('CARGO_TARGET_DIR') or 'unset'
    print(json.dumps({'target_directory': target, 'workspace_root': os.getcwd()}))
    sys.exit(0)
sys.exit(int(os.environ.get('FAKE_STATUS', '0')))
'''


class StandIn:
    """A stand-in `cargo` and `rustc` first on PATH, logging every call, in a committed checkout."""

    def __init__(self, root):
        self.root = Path(root)
        self.bin = self.root / 'bin'
        self.bin.mkdir(parents=True)
        self.log = self.root / 'calls.jsonl'
        script = self.bin / 'tool.py'
        script.write_text(FAKE_TOOL)
        for tool in ('cargo', 'rustc'):
            if WINDOWS:
                (self.bin / (tool + '.cmd')).write_text(
                    '@echo off\r\nset FAKE_TOOL=%s\r\n"%s" "%s" %%*\r\nexit /b %%ERRORLEVEL%%\r\n'
                    % (tool, sys.executable, script))
            else:
                path = self.bin / tool
                path.write_text('#!/bin/sh\nFAKE_TOOL=%s exec "%s" "%s" "$@"\n' % (tool, sys.executable, script))
                path.chmod(0o755)
        self.work = self.root / 'work'
        (self.work / '.cargo').mkdir(parents=True)
        (self.work / '.cargo/config.toml').write_text(
            '[alias]\nqa = "run -p rdy-qa --features gate-graph --profile gate --bin qa-gate --"\n')
        (self.work / 'Cargo.lock').write_text('# stand-in lockfile\n')
        git(self.work, 'init', '-q')
        git(self.work, 'add', '-A')
        git(self.work, 'commit', '-q', '-m', 'stand-in')

    def env(self, **extra):
        env = clean_env(FAKE_LOG=str(self.log), **extra)
        env['PATH'] = str(self.bin) + os.pathsep + env.get('PATH', '')
        return env

    def calls(self, tool='cargo'):
        if not self.log.exists():
            return []
        rows = [json.loads(line) for line in self.log.read_text().splitlines() if line.strip()]
        return [row for row in rows if row['tool'] == tool]

    def launched(self):
        return [row for row in self.calls() if row['args'][:1] == ['qa']]


class GateBuild(unittest.TestCase):

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix='gate-build-'))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.helper = load_helper()

    def test_r700g_old_timestamp_source_rebuilds_before_launch(self):
        self.assertIsNotNone(shutil.which('cargo'), 'the fixture needs cargo on PATH')
        self.assertIsNotNone(shutil.which('git'), 'the fixture needs git on PATH')
        work = make_fixture(self.tmp, 'old')
        source = work / 'src/main.rs'
        # The old source is well in the past, so its build outputs are newer than it.
        past = time.time() - 3600
        os.utime(source, (past, past))
        old_stat = source.stat()

        # Plant the old outputs: an ordinary build of the old source into a kept target.
        planted = self.tmp / 'planted'
        built = subprocess.run(['cargo', 'qa'], cwd=work, env=clean_env(CARGO_TARGET_DIR=str(planted)),
                               capture_output=True, text=True)
        self.assertEqual(built.returncode, 0, built.stderr)
        self.assertIn('behavior=old', built.stdout)

        # A same-length change, committed, with the earlier mtime restored.
        old_text = source.read_text()
        new_text = FIXTURE_MAIN % 'new'
        self.assertEqual(len(old_text), len(new_text))
        source.write_text(new_text)
        git(work, 'commit', '-q', '-am', 'new')
        os.utime(source, ns=(old_stat.st_atime_ns, old_stat.st_mtime_ns))
        self.assertEqual(source.stat().st_mtime_ns, old_stat.st_mtime_ns)
        self.assertEqual(source.stat().st_size, old_stat.st_size)

        receipt = self.tmp / 'qa/gate-launch.json'
        marker = self.tmp / 'marker'
        env = clean_env(GATE_FIXTURE_MARKER=str(marker))
        before = listing(planted)
        self.assertTrue(before)

        # The kept target, and an empty directory that already exists, refuse before anything runs.
        existing = self.tmp / 'existing-empty'
        existing.mkdir()
        for target, why in ((planted, 'exists'), (existing, 'exists')):
            with self.subTest(target=target.name):
                out = run_helper(work, ['--target-dir', str(target), '--receipt', str(receipt), 'cargo', 'qa'], env)
                self.assertEqual(out.returncode, self.helper.REFUSED, out.stdout + out.stderr)
                self.assertIn(why, out.stderr)
                self.assertNotIn('behavior=', out.stdout)
                self.assertFalse(marker.exists())
        self.assertEqual(listing(planted), before)
        self.assertEqual(os.listdir(existing), [])

        # A new target compiles the committed source and runs its new behaviour.
        fresh = self.tmp / 'targets' / 'fresh'
        out = run_helper(work, ['--target-dir', str(fresh), '--receipt', str(receipt), 'cargo', 'qa'], env)
        self.assertEqual(out.returncode, 0, out.stdout + out.stderr)
        self.assertIn('behavior=new', out.stdout)
        self.assertNotIn('behavior=old', out.stdout)
        self.assertEqual(marker.read_text(), 'new')
        self.assertEqual(listing(planted), before)

        rows = launches(receipt)
        self.assertEqual([row['refusal'] is None for row in rows], [False, False, True])
        last = rows[-1]
        self.assertEqual(last['checkout_sha'], git(work, 'rev-parse', 'HEAD'))
        self.assertEqual(last['source_tree'], git(work, 'rev-parse', 'HEAD^{tree}'))
        self.assertEqual(last['dirty'], [])
        self.assertEqual(last['status'], 0)
        self.assertEqual(Path(last['target_dir']), Path(os.path.realpath(fresh)))
        self.assertEqual(last['command'], ['cargo', 'qa'])
        self.assertTrue(last['lockfile_sha256'])
        self.assertTrue(last['host'])
        self.assertIn('rustc', last['toolchain']['rustc'])

    def test_r700g_every_runner_checks_before_launch(self):
        # Every gate job, the first run and the retry, self-hosted and hosted, launches through the helper.
        doc = yaml.safe_load((WORKFLOWS / 'gate.yml').read_text())
        text = (WORKFLOWS / 'gate.yml').read_text()
        self.assertNotIn('gate-target', text)
        self.assertNotIn('CARGO_TARGET_DIR', text)
        python = {'linux': 'python3 -B scripts/ci/gate_build.py --target-dir ',
                  'macos': 'python3 -B scripts/ci/gate_build.py --target-dir ',
                  'windows': 'python -B scripts/ci/gate_build.py --target-dir '}
        for name, job in doc['jobs'].items():
            with self.subTest(job=name):
                targets = []
                for step in job['steps']:
                    run = step.get('run', '')
                    if 'cargo qa' not in run:
                        continue
                    lines = run.splitlines()
                    [line] = [l.strip() for l in lines if 'cargo qa' in l]
                    self.assertTrue(line.startswith(python[name]), line)
                    self.assertIn(' cargo qa --tier release ', line)
                    # the interpreter is checked before the launch, so a missing one fails first
                    check = next(i for i, l in enumerate(lines) if 'gate_build.py needs' in l)
                    self.assertLess(check, next(i for i, l in enumerate(lines) if 'cargo qa' in l))
                    targets.append(re.search(r'--target-dir (\S+) cargo qa', line).group(1))
                    setting = next(l for l in lines if l.strip().startswith(('target=', '$target =')))
                    for word in ('RUNNER_TEMP', 'GITHUB_RUN_ID', 'GITHUB_RUN_ATTEMPT', 'gate-build-'):
                        self.assertIn(word, setting)
                self.assertEqual(len(targets), 2)
                gate, retry = (step_named(job, 'Release gate (Windows tier)' if name == 'windows' else 'Release gate'),
                               step_named(job, 'Retry failed binaries once'))
                self.assertIn('-retry', retry['run'])
                self.assertNotIn('-retry', gate['run'])
                # the report and the launch receipts stay in the workspace, outside the compiled outputs
                uploads = [s for s in job['steps'] if str(s.get('uses', '')).startswith('actions/upload-artifact@')]
                self.assertIn('target/qa/gate-launch.json', uploads[-1]['with']['path'])
                self.assertIn('target/qa/report.*', uploads[-1]['with']['path'])
        inner = (ROOT / 'scripts/ci/windows_gate_inner.ps1').read_text()
        qa_lines = [l.strip() for l in inner.splitlines() if 'cargo qa' in l and not l.strip().startswith('#')]
        self.assertEqual(len(qa_lines), 3)
        for line in qa_lines:
            self.assertTrue(line.startswith('& $python -B $gateBuild --target-dir $target cargo qa '), line)
        self.assertIn("$gateBuild = Join-Path $Work 'scripts\\ci\\gate_build.py'", inner)
        self.assertIn("$target = Join-Path $Work ('target\\gate-build-' + [guid]::NewGuid().ToString('N'))", inner)
        probe = inner.index('$python = $null')
        self.assertLess(probe, inner.index(qa_lines[0]))
        self.assertLess(inner.index('cargo fetch --locked'), probe)
        self.assertIn("Write-Output 'Python 3.9 or later is missing: gate_build.py needs it'", inner)
        self.assertIn('if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }', inner[inner.index(qa_lines[-1]):])

        # The helper itself: a refusal runs no Cargo command; a launch passes the child's status on.
        stand = StandIn(self.tmp / 'stand')
        receipt = self.tmp / 'receipt.json'

        def launch(target, env=None, command=('cargo', 'qa', '--tier', 'release')):
            return run_helper(stand.work, ['--target-dir', str(target), '--receipt', str(receipt)] + list(command),
                              env or stand.env())

        nonempty = self.tmp / 'nonempty'
        nonempty.mkdir()
        (nonempty / 'old').write_text('stale')
        out = launch(nonempty)
        self.assertEqual(out.returncode, self.helper.REFUSED, out.stderr)
        self.assertEqual(stand.calls('cargo') + stand.calls('rustc'), [])

        if WINDOWS:
            import _winapi
            linked = self.tmp / 'linked'
            _winapi.CreateJunction(str(nonempty), str(linked))
        else:
            linked = self.tmp / 'linked'
            os.symlink(nonempty, linked)
        out = launch(linked)
        self.assertEqual(out.returncode, self.helper.REFUSED, out.stderr)
        self.assertEqual(stand.calls('cargo') + stand.calls('rustc'), [])

        for variable, value in (('RUSTC_WRAPPER', 'sccache'), ('RUSTC_WORKSPACE_WRAPPER', 'wrap'),
                                ('CARGO_BUILD_RUSTC_WRAPPER', 'sccache'), ('CARGO_BUILD_TARGET_DIR', 'elsewhere'),
                                ('CARGO_BUILD_TARGET', 'x86_64-unknown-linux-gnu'),
                                ('CARGO_PROFILE_GATE_OPT_LEVEL', '0'), ('CARGO_PROFILE_RELEASE_LTO', 'true')):
            with self.subTest(variable=variable):
                target = self.tmp / ('env-' + variable)
                out = launch(target, stand.env(**{variable: value}))
                self.assertEqual(out.returncode, self.helper.REFUSED, out.stderr)
                self.assertIn(variable, out.stderr)
                self.assertFalse(target.exists())
                self.assertEqual(stand.calls('cargo'), [])

        # Cargo reports another effective target: refused before the gate starts.
        out = launch(self.tmp / 'redirected', stand.env(FAKE_METADATA_TARGET=str(self.tmp / 'kept')))
        self.assertEqual(out.returncode, self.helper.REFUSED, out.stderr)
        self.assertIn('effective target', out.stderr)
        self.assertEqual(stand.launched(), [])

        # A modified tracked file: refused, since the checkout SHA would not name the source.
        (stand.work / 'Cargo.lock').write_text('# changed\n')
        out = launch(self.tmp / 'dirty')
        self.assertEqual(out.returncode, self.helper.REFUSED, out.stderr)
        self.assertIn('Cargo.lock', out.stderr)
        self.assertEqual(stand.launched(), [])
        git(stand.work, 'checkout', '--', 'Cargo.lock')

        # The first run and the retry each get a new empty target; the gate's status passes through.
        for status, target in ((0, 'first'), (1, 'retry'), (30, 'ceiling')):
            with self.subTest(status=status):
                out = launch(self.tmp / 'runs' / target, stand.env(FAKE_STATUS=str(status)))
                self.assertEqual(out.returncode, status, out.stderr)
        runs = stand.launched()
        self.assertEqual([Path(r['target']).name for r in runs], ['first', 'retry', 'ceiling'])
        for row in runs:
            self.assertEqual((row['wrapper'], row['workspace_wrapper']), ('', ''))
        rows = launches(receipt)
        self.assertEqual([row['status'] for row in rows if row['refusal'] is None], [0, 1, 30])
        self.assertEqual(len([row for row in rows if row['refusal'] is not None]), 11)

    def test_r700g_build_keeps_every_selected_identity(self):
        # The launch changes where the gate builds, never what it selects: the same alias, so the same
        # normal qa-gate executable, profile and features, and the same arguments on every line.
        config = (ROOT / '.cargo/config.toml').read_text()
        self.assertIn('qa = "run -p rdy-qa --features gate-graph --profile gate --bin qa-gate --"', config)
        old = {'linux': ('cargo qa --tier release --budget-secs "$GATE_BUDGET_SECS" --ceiling-secs "$GATE_CEILING_SECS" '
                         '--require-all --tmp-root "$GATE_TMP" || status=$?',
                         'cargo qa --tier release --budget-secs "$left" --ceiling-secs "$left" --require-all --tmp-root '
                         '"$GATE_TMP" --retry-failed target/qa/report.json ${GATE_FLAKE_LINKS:+--flake-links '
                         '"$GATE_FLAKE_LINKS"}'),
               'windows': ('cargo qa --tier release --platform-tier windows --budget-secs $env:GATE_BUDGET_SECS '
                           '--ceiling-secs $env:GATE_CEILING_SECS --require-all --tmp-root $env:GATE_TMP',
                           'cargo qa --tier release --platform-tier windows --budget-secs $left --ceiling-secs $left '
                           '--require-all --tmp-root $env:GATE_TMP --retry-failed target\\qa\\report.json @flake')}
        old['macos'] = old['linux']
        doc = yaml.safe_load((WORKFLOWS / 'gate.yml').read_text())
        for name, job in doc['jobs'].items():
            with self.subTest(job=name):
                lines = [l.strip() for s in job['steps'] for l in s.get('run', '').splitlines() if 'cargo qa' in l]
                self.assertEqual([l[l.index('cargo qa'):] for l in lines], list(old[name]))
        inner = (ROOT / 'scripts/ci/windows_gate_inner.ps1').read_text()
        for args in ('cargo qa --tier release --platform-tier windows --budget-secs $BudgetSecs --require-all',
                     'cargo qa --tier nightly --skip-perf --require-all', 'cargo qa --skip-perf --require-all'):
            self.assertIn('--target-dir $target ' + args + '\n', inner.replace('\r\n', '\n'))

        # The helper passes every argument to `cargo qa` unchanged and in order.
        stand = StandIn(self.tmp / 'stand')
        command = ['cargo', 'qa', '--tier', 'release', '--platform-tier', 'windows', '--budget-secs', '17',
                   '--require-all', '--tmp-root', 'a b', '--retry-failed', 'target/qa/report.json',
                   '--flake-links', 'x=https://example.invalid/1']
        receipt = self.tmp / 'receipt.json'
        out = run_helper(stand.work, ['--target-dir', str(self.tmp / 't'), '--receipt', str(receipt)] + command,
                         stand.env())
        self.assertEqual(out.returncode, 0, out.stderr)
        [run] = stand.launched()
        self.assertEqual(run['args'], command[1:])
        [row] = launches(receipt)
        self.assertEqual(row['command'], command)
        self.assertEqual(row['qa_alias'], 'run -p rdy-qa --features gate-graph --profile gate --bin qa-gate --')
        self.assertEqual((row['profile'], row['features']), ('gate', ['gate-graph']))
        self.assertEqual(row['host'], 'fake-host-triple')

        # Only `cargo qa` launches: another command, a toolchain or a Cargo option before the alias would
        # change what is built or where.
        for i, wrong in enumerate((['cargo', 'test', '--workspace'], ['cargo', '+nightly', 'qa'],
                                   ['cargo', '--config', 'x=1', 'qa'], ['qa'], [], ['cargo'], ['sh', '-c', 'cargo qa'])):
            with self.subTest(command=wrong):
                target = self.tmp / ('wrong-%d' % i)
                out = run_helper(stand.work, ['--target-dir', str(target), '--receipt', str(receipt)] + wrong,
                                 stand.env())
                self.assertEqual(out.returncode, self.helper.REFUSED, out.stderr)
                self.assertFalse(target.exists())
        self.assertEqual(len(stand.launched()), 1)

        # The receipt never sits inside the compiled outputs.
        target = self.tmp / 'own'
        out = run_helper(stand.work, ['--target-dir', str(target), '--receipt', str(target / 'qa/gate-launch.json'),
                                      'cargo', 'qa'], stand.env())
        self.assertEqual(out.returncode, self.helper.REFUSED, out.stderr)
        self.assertEqual(len(stand.launched()), 1)

        # In a real build the gate is the normal executable in the profile directory, not a test harness.
        self.assertIsNotNone(shutil.which('cargo'), 'the fixture needs cargo on PATH')
        work = make_fixture(self.tmp / 'real', 'new')
        fresh = self.tmp / 'real-target'
        out = run_helper(work, ['--target-dir', str(fresh), '--receipt', str(receipt), 'cargo', 'qa'], clean_env())
        self.assertEqual(out.returncode, 0, out.stdout + out.stderr)
        exe = Path(re.search(r'^exe=(.*)$', out.stdout, re.M).group(1).strip())
        self.assertEqual(exe, Path(os.path.realpath(fresh)) / 'gate' / ('qa-gate' + EXE))


def step_named(job, name):
    [step] = [s for s in job['steps'] if s.get('name') == name]
    return step


if __name__ == '__main__':
    unittest.main()
