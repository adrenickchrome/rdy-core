"""The gate's clean, verified warm and same-job retry launches (scripts/ci/gate_build.py).

The clean first launch claims an empty target. A passing warm-enabled launch records content identities
and the complete test inventory, including ignored tests; a later launch verifies both before the gate.
The job's failed-binary retry still checks the run identity and first report. Real Cargo fixtures exercise
source freshness and inventory, while the other control-flow cases use stand-in tools on PATH.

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
from unittest.mock import patch

import yaml  # test-only, hash-pinned in tests/ci/requirements-release-producers.txt

ROOT = Path(__file__).resolve().parents[2]
HELPER = ROOT / 'scripts/ci/gate_build.py'
WORKFLOWS = ROOT / '.github/workflows'
WINDOWS = os.name == 'nt'
EXE = '.exe' if WINDOWS else ''

# The variables that would move the build's outputs, wrap the compiler or change the gate profile.
LEAKS = ('CARGO_TARGET_DIR', 'CARGO_BUILD_TARGET_DIR', 'CARGO_BUILD_BUILD_DIR', 'CARGO_BUILD_TARGET', 'RUSTC_WRAPPER',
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


# A gate that fails its first run with one failed binary in target/qa/report.json, and passes its retry,
# printing the report the retry read.
RETRY_MAIN = '''const BEHAVIOR: &str = "%s";

fn main() {
    let exe = std::env::current_exe().expect("current exe");
    let args: Vec<String> = std::env::args().skip(1).collect();
    println!("behavior={BEHAVIOR}");
    println!("exe={}", exe.display());
    if let Some(i) = args.iter().position(|a| a == "--retry-failed") {
        let report = std::fs::read_to_string(&args[i + 1]).expect("the first report");
        println!("retried={}", report.trim());
        return;
    }
    std::fs::create_dir_all("target/qa").expect("the report directory");
    std::fs::write("target/qa/report.json", "{\\"failed_binaries\\": [\\"rdy-qa/test/io_more\\"]}")
        .expect("the report");
    std::process::exit(1);
}
'''


def make_fixture(root, behavior='old', main=FIXTURE_MAIN):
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
    (work / 'src/main.rs').write_text(main % behavior)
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
    if args == ['--print', 'sysroot']:
        print(os.environ.get('FAKE_SYSROOT') or os.path.dirname(os.path.dirname(os.path.abspath(sys.argv[0]))))
        sys.exit(0)
    version = os.environ.get('FAKE_RUSTC_VERSION', '0.0.0-fake')
    print('rustc %s\nbinary: rustc\nhost: fake-host-triple\nrelease: %s' % (version, version))
    sys.exit(0)
if args[:1] == ['-V']:
    print('cargo 0.0.0-fake')
    sys.exit(0)
if args[:1] == ['metadata']:
    target = os.environ.get('FAKE_METADATA_TARGET') or os.environ.get('CARGO_TARGET_DIR') or 'unset'
    print(json.dumps({'target_directory': target, 'workspace_root': os.getcwd()}))
    sys.exit(0)
if 'FAKE_FAILED' in os.environ and '--retry-failed' not in args:
    os.makedirs(os.path.join('target', 'qa'), exist_ok=True)
    with open(os.path.join('target', 'qa', 'report.json'), 'w') as f:
        json.dump({'failed_binaries': [b for b in os.environ['FAKE_FAILED'].split(',') if b]}, f)
if args[:1] == ['qa'] and 'FAKE_GATE_PROBE' in os.environ:
    with open(os.environ['FAKE_GATE_PROBE'], 'a') as f:
        f.write(json.dumps({'target': os.environ['CARGO_TARGET_DIR'],
                            'contents': os.listdir(os.environ['CARGO_TARGET_DIR'])}) + '\n')
    with open(os.path.join(os.environ['CARGO_TARGET_DIR'], 'gate-ran'), 'w') as f:
        f.write('new run')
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
        if WINDOWS:
            (self.root / 'fake-sysroot' / 'bin').mkdir(parents=True)
            (self.root / 'fake-sysroot' / 'bin' / 'rustc.exe').write_bytes(b'fixture compiler identity')
        (self.work / '.cargo').mkdir(parents=True)
        (self.work / '.cargo/config.toml').write_text(
            '[alias]\nqa = "run -p rdy-qa --features gate-graph --profile gate --bin qa-gate --"\n')
        (self.work / 'Cargo.lock').write_text('# stand-in lockfile\n')
        git(self.work, 'init', '-q')
        git(self.work, 'add', '-A')
        git(self.work, 'commit', '-q', '-m', 'stand-in')

    def env(self, **extra):
        env = clean_env(FAKE_LOG=str(self.log),
                        FAKE_SYSROOT=str(self.root / 'fake-sysroot') if WINDOWS else str(self.root), **extra)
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

    @unittest.skipIf(WINDOWS, 'the empty main is selected on Unix, not Windows')
    def test_r710g_linux_custom_harness_empty_listing_is_kept_and_compared(self):
        # The gate's rdy-daemon/test/windows_lifecycle has a non-libtest main with no
        # Unix body: both --list and --list --ignored yield empty stdout on Linux/macOS.
        # Pin that source fact without compiling the repository's workspace in tests/ci.
        source = (ROOT / 'crates/rdy-daemon/tests/windows_lifecycle.rs').read_text()
        self.assertRegex(source, r'(?s)fn main\(\) \{\s*#\[cfg\(windows\)\]\s*native::main\(\);\s*\}\s*$')
        binary = self.tmp / ('windows_lifecycle' + EXE)
        binary.write_bytes(b'fixture')
        row = {'key': 'rdy-daemon/test/windows_lifecycle', 'path': binary.name,
               'listing': '', 'count': None, 'ignored_listing': '', 'ignored_count': None}
        with patch.object(self.helper, 'output', return_value='') as output:
            self.assertEqual(self.helper.list_inventory(str(self.tmp), [row], str(self.tmp), {}), [row])
            self.assertCountEqual([call.args[0][1:] for call in output.call_args_list],
                                  [['--list'], ['--list', '--ignored']])
            altered = dict(row, listing='a changed unusable listing\n')
            self.assertNotEqual(self.helper.list_inventory(str(self.tmp), [altered], str(self.tmp), {}),
                                [altered])

    def test_gr73_windows_lifecycle_lists_without_a_run(self):
        # Windows windows_lifecycle.rs has its own main: it answers --list in libtest's shape and
        # exits before any test. The Windows runner must verify the actual output; this pins its
        # source shape.
        binary = self.tmp / 'windows_lifecycle.exe'
        binary.write_bytes(b'fixture')
        source = (ROOT / 'crates/rdy-daemon/tests/windows_lifecycle.rs').read_text()
        names = re.findall(r'"(wx17_native_[a-z_]+)",', source.split('const TESTS:')[1].split('];')[0])
        self.assertTrue(names)
        main = source.split('pub fn main() {')[1]
        serve = main.index('a == "serve"')
        answer = main.index('a == "--list"')
        loop = main.index('for (name, test) in TESTS')
        self.assertLess(serve, answer)
        self.assertLess(answer, loop)
        listed = main[answer:loop]
        for line in ('a == "--ignored"', 'println!("{name}: test");', 'println!();',
                     'println!("{listed} tests, 0 benchmarks");', 'std::process::exit(0);'):
            self.assertIn(line, listed)
        listing = ''.join('%s: test\n' % name for name in names)
        listing += '\n%d tests, 0 benchmarks\n' % len(names)
        ignored = '0 tests, 0 benchmarks\n'
        row = {'key': 'rdy-daemon/test/windows_lifecycle', 'path': binary.name,
               'listing': listing, 'count': len(names), 'ignored_listing': ignored, 'ignored_count': 0}
        with patch.object(self.helper, 'output',
                          side_effect=lambda args, *_: ignored if '--ignored' in args else listing):
            self.assertEqual(self.helper.list_inventory(str(self.tmp), [row], str(self.tmp), {}), [row])
            changed = dict(row, listing=listing.replace(names[0], names[0] + '_changed'))
            self.assertNotEqual(self.helper.list_inventory(str(self.tmp), [changed], str(self.tmp), {}),
                                [changed])
        with self.assertRaisesRegex(self.helper.Refusal, 'mismatched --list count'):
            self.helper.listed_test_count('tests::passes: test\n2 tests, 0 benchmarks\n')

    @unittest.skipIf(WINDOWS, 'real Cargo fixture uses a POSIX shell wrapper')
    def test_r710g_unlisted_binary_stays_in_warm_inventory_and_refuses_change(self):
        work = make_fixture(self.tmp)
        (work / 'tests').mkdir()
        (work / 'tests/unlisted.rs').write_text('fn main() {}\n')
        with (work / 'Cargo.toml').open('a') as manifest:
            manifest.write('\n[[test]]\nname = "unlisted"\npath = "tests/unlisted.rs"\nharness = false\n')
        git(work, 'add', '-A')
        git(work, 'commit', '-q', '-m', 'custom test executable')
        launch, target, receipt = self.real_warm_launch(work)
        cold = launch('1')
        self.assertEqual(cold.returncode, 0, cold.stdout + cold.stderr)
        self.assertIn('unusable --list:', cold.stdout)
        self.assertIn('/test/unlisted', cold.stdout)
        owner_path = Path(str(target) + '.owner.json')
        owner = json.loads(owner_path.read_text())
        self.assertTrue(owner['warm_ready'], cold.stdout + cold.stderr)
        [unlisted] = [row for row in owner['test_inventory'] if row['key'].endswith('/test/unlisted')]
        self.assertEqual((unlisted['listing'], unlisted['count'], unlisted['ignored_listing'],
                          unlisted['ignored_count']), ('', None, '', None))
        warm = launch('2')
        self.assertEqual(warm.returncode, 0, warm.stdout + warm.stderr)
        self.assertIn('unusable --list:', warm.stdout)
        self.assertEqual([row['mode'] for row in launches(receipt)], ['warm-cold', 'warm-reuse'])
        # The warm launch rewrote the record; tamper with that one, not the cold launch's. On macOS
        # Cargo re-copies qa-gate on each run, so the cold record's artifact digest is stale there.
        owner = json.loads(owner_path.read_text())
        [unlisted] = [row for row in owner['test_inventory'] if row['key'].endswith('/test/unlisted')]
        unlisted['listing'] = 'changed custom executable output\n'
        owner['test_inventory_sha256'] = self.helper.inventory_digest(owner['test_inventory'])
        owner_path.write_text(json.dumps(owner))
        owner_path.chmod(0o600)
        marker = self.tmp / 'not-launched'
        denied = launch('3', marker)
        self.assertEqual(denied.returncode, self.helper.REFUSED, denied.stdout + denied.stderr)
        self.assertIn('warm test inventory differs', denied.stderr)
        self.assertFalse(marker.exists(), 'the gate ran after an unusable listing changed')

    def test_r710g_failed_warm_source_starts_clean_and_retries(self):
        for prior in ('failed', 'claimed', 'retried', 'no-inventory'):
            with self.subTest(prior=prior):
                stand = StandIn(self.tmp / prior)
                target = self.tmp / prior / 'warm'
                receipt = self.tmp / prior / 'receipt.json'
                probe = self.tmp / prior / 'probe.jsonl'
                job = dict(GITHUB_REPOSITORY='owner/repo', GITHUB_WORKSPACE=str(stand.work),
                           GITHUB_JOB='linux', GITHUB_RUN_ID='1', GITHUB_RUN_ATTEMPT='1')

                def launch(run='1', attempt='1', **extra):
                    return run_helper(stand.work, ['--target-dir', str(target), '--warm-job-target',
                                                    '--receipt', str(receipt), 'cargo', 'qa', '--tier', 'release'],
                                      stand.env(FAKE_GATE_PROBE=str(probe),
                                                **dict(job, GITHUB_RUN_ID=run,
                                                       GITHUB_RUN_ATTEMPT=attempt, **extra)))

                first = launch(FAKE_STATUS='1', FAKE_FAILED='rdy-qa/test/io') if prior != 'no-inventory' else launch()
                self.assertEqual(first.returncode, 0 if prior == 'no-inventory' else 1, first.stderr)
                owner_path = Path(str(target) + '.owner.json')
                owner = json.loads(owner_path.read_text())
                self.assertFalse(owner['warm_ready'])
                if prior == 'claimed':
                    owner['state'] = 'claimed'
                    owner_path.write_text(json.dumps(owner))
                    owner_path.chmod(0o600)
                if prior == 'retried':
                    retried = run_helper(stand.work, ['--target-dir', str(target), '--retry-job-target',
                                                      '--receipt', str(receipt), 'cargo', 'qa', '--tier', 'release',
                                                      '--retry-failed', 'target/qa/report.json'], stand.env(**job))
                    self.assertEqual(retried.returncode, 0, retried.stderr)
                before = listing(target)
                self.assertIn('gate-ran', before)
                (target / 'old-output').write_text('must not survive')
                for run, attempt in (('1', '2'), ('2', '1')):
                    result = launch(run=run, attempt=attempt, FAKE_STATUS='1', FAKE_FAILED='rdy-qa/test/io')
                    self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                    row = launches(receipt)[-1]
                    self.assertEqual(row['mode'], 'warm-clean-after-unready')
                    self.assertTrue(row['clean_after_unready'])
                    # the helper records the resolved path (macOS temp dirs are under the /var link)
                    self.assertEqual(row['target_dir'], os.path.realpath(target))
                    self.assertFalse((target / 'old-output').exists())
                    (target / 'old-output').write_text('must not survive')
                probes = [json.loads(line) for line in probe.read_text().splitlines()]
                self.assertEqual([p['contents'] for p in probes], [[], [], []])
                # The new launch's failed-binary retry is still bound to this path and report.
                retried = run_helper(stand.work, ['--target-dir', str(target), '--retry-job-target',
                                                  '--receipt', str(receipt), 'cargo', 'qa', '--tier', 'release',
                                                  '--retry-failed', 'target/qa/report.json'],
                                     stand.env(**dict(job, GITHUB_RUN_ID='2')))
                self.assertEqual(retried.returncode, 0, retried.stdout + retried.stderr)
                self.assertEqual(stand.launched()[-1]['target'], os.path.realpath(target))

    def test_r710g_unready_refuses_changed_inputs_and_failed_cleanup(self):
        stand = StandIn(self.tmp / 'stand')
        target = self.tmp / 'warm'
        receipt = self.tmp / 'receipt.json'
        args = self.helper.parse(['--target-dir', str(target), '--warm-job-target', '--receipt',
                                  str(receipt), 'cargo', 'qa', '--tier', 'release'])
        self.assertEqual(self.helper.launch(args, env=stand.env(FAKE_STATUS='1'), cwd=str(stand.work)), 1)
        original = listing(target)
        owner = Path(str(target) + '.owner.json')
        saved = owner.read_bytes()
        calls = len(stand.launched())
        for env, reason in ((stand.env(FAKE_RUSTC_VERSION='changed'), 'toolchain'),
                            (stand.env(GITHUB_JOB='other'), 'job')):
            with self.subTest(reason=reason):
                out = run_helper(stand.work, ['--target-dir', str(target), '--warm-job-target',
                                              '--receipt', str(receipt), 'cargo', 'qa', '--tier', 'release'], env)
                self.assertEqual(out.returncode, self.helper.REFUSED, out.stderr)
                self.assertIn(reason, out.stderr)
                self.assertEqual(listing(target), original)
                self.assertEqual(owner.read_bytes(), saved)
                self.assertEqual(len(stand.launched()), calls)
        real = self.helper.shutil.rmtree
        def cannot_remove(path):
            raise OSError('cannot remove')
        self.helper.shutil.rmtree = cannot_remove
        try:
            status = self.helper.launch(args, env=stand.env(), cwd=str(stand.work))
        finally:
            self.helper.shutil.rmtree = real
        self.assertEqual(status, self.helper.REFUSED)
        self.assertEqual(listing(target), original)
        self.assertEqual(owner.read_bytes(), saved)
        self.assertEqual(len(stand.launched()), calls)

    def real_warm_launch(self, work, cargo_home=None):
        """Real Cargo compiles the gate and its test inventory, even through the qa alias."""
        bin_dir = self.tmp / 'cargo-bin'
        bin_dir.mkdir()
        wrapper = bin_dir / 'cargo'
        actual = shutil.which('cargo')
        wrapper.write_text('#!/bin/sh\nprintf "%%s\\n" "$*" >> "$GATE_FIXTURE_CARGO_LOG"\nif [ "$1" = qa ]; then shift; "%s" test --profile gate --no-run --locked >/dev/null || exit $?; exec "%s" qa "$@"; fi\nexec "%s" "$@"\n'
                           % ((actual,) * 3))
        wrapper.chmod(0o755)
        target = self.tmp / 'warm-target'
        receipt = self.tmp / 'receipt.json'
        job = dict(GITHUB_REPOSITORY='owner/repo', GITHUB_WORKSPACE=str(work), GITHUB_JOB='linux',
                   GITHUB_RUN_ATTEMPT='1')

        def launch(run, marker=None):
            extra = dict(job, GITHUB_RUN_ID=run, GATE_FIXTURE_CARGO_LOG=str(self.tmp / 'cargo-calls'))
            if cargo_home is not None:
                extra['CARGO_HOME'] = str(cargo_home)
            if marker is not None:
                extra['GATE_FIXTURE_MARKER'] = str(marker)
            return run_helper(work, ['--target-dir', str(target), '--warm-job-target', '--receipt',
                                     str(receipt), 'cargo', 'qa', '--tier', 'release'],
                              clean_env(PATH=str(bin_dir) + os.pathsep + os.environ['PATH'], **extra))
        return launch, target, receipt

    @unittest.skipIf(WINDOWS, 'real Cargo fixture uses a POSIX shell wrapper')
    def test_r710g3_gate_boundary_mutation_refuses_current_launch(self):
        # The wrapper changes an input only when the gate command starts, after the helper's
        # last preflight digest. Both replacements retain the old size and mtime, so Cargo
        # can run the old binary successfully despite reading changed source/config bytes.
        for kind in ('source', 'config'):
            with self.subTest(kind=kind):
                root = self.tmp / kind
                root.mkdir()
                work = make_fixture(root)
                home = root / 'cargo-home'
                home.mkdir()
                if kind == 'source':
                    source = work / 'src/main.rs'
                    victim = work / 'src/linked.rs'
                    victim.write_text(source.read_text())
                    source.unlink()
                    source.symlink_to('linked.rs')
                    git(work, 'add', '-A')
                    git(work, 'commit', '-q', '-m', 'internal link')
                    git(work, 'config', 'core.trustctime', 'false')
                else:
                    victim = home / 'config.toml'
                    victim.write_text('[build]\nrustflags = ["--cfg", "before"]\n')
                bin_dir = root / 'bin'
                bin_dir.mkdir()
                wrapper = bin_dir / 'cargo'
                actual = shutil.which('cargo')
                wrapper.write_text(
                    '#!/bin/sh\nif [ "$1" = qa ]; then\n'
                    '  if [ -n "$GATE_SWAP_SOURCE" ]; then cp -p "$GATE_SWAP_SOURCE" "$GATE_SWAP_DEST"; fi\n'
                    '  shift\n  "%s" test --profile gate --no-run --locked >/dev/null || exit $?\n'
                    '  exec "%s" qa "$@"\nfi\nexec "%s" "$@"\n' % ((actual,) * 3))
                wrapper.chmod(0o755)
                target = root / 'warm-target'
                receipt = root / 'receipt.json'
                marker = root / 'marker'
                job = dict(GITHUB_REPOSITORY='owner/repo', GITHUB_WORKSPACE=str(work),
                           GITHUB_JOB='linux', GITHUB_RUN_ATTEMPT='1')

                def launch(run, **extra):
                    env = clean_env(PATH=str(bin_dir) + os.pathsep + os.environ['PATH'],
                                    CARGO_HOME=str(home), GATE_FIXTURE_MARKER=str(marker),
                                    **dict(job, GITHUB_RUN_ID=run), **extra)
                    return run_helper(work, ['--target-dir', str(target), '--warm-job-target',
                                             '--receipt', str(receipt), 'cargo', 'qa', '--tier', 'release'], env)

                if kind == 'source':
                    stamp = victim.stat().st_mtime_ns - 3600 * 10**9
                    os.utime(victim, ns=(stamp, stamp))
                    git(work, 'update-index', '--refresh')
                cold = launch('1')
                self.assertEqual(cold.returncode, 0, cold.stdout + cold.stderr)
                self.assertEqual(marker.read_text(), 'old')
                self.assertTrue(json.loads(Path(str(target) + '.owner.json').read_text())['warm_ready'])
                marker.unlink()
                altered = root / 'altered'
                altered.write_text(FIXTURE_MAIN % 'new' if kind == 'source'
                                   else '[build]\nrustflags = ["--cfg", "after_"]\n')
                old = victim.stat()
                self.assertEqual(altered.stat().st_size, old.st_size)
                os.utime(altered, ns=(old.st_atime_ns, old.st_mtime_ns))
                swapped = launch('2', GATE_SWAP_SOURCE=str(altered), GATE_SWAP_DEST=str(victim))
                self.assertEqual(marker.read_text(), 'old', swapped.stdout + swapped.stderr)
                self.assertEqual(swapped.returncode, self.helper.REFUSED, swapped.stdout + swapped.stderr)
                self.assertIn('warm build inputs changed during the gate', swapped.stderr)
                row = launches(receipt)[-1]
                self.assertEqual(row['mode'], 'warm-reuse')
                self.assertEqual(row['status'], self.helper.REFUSED)
                self.assertIn('warm build inputs changed during the gate', row['refusal'])
                owner = json.loads(Path(str(target) + '.owner.json').read_text())
                self.assertFalse(owner['warm_ready'])
                self.assertEqual(owner['status'], self.helper.REFUSED)

    @unittest.skipIf(WINDOWS, 'real Cargo fixture uses a POSIX shell wrapper')
    def test_r710g3_gate_boundary_mutation_keeps_child_failure(self):
        work = make_fixture(self.tmp)
        source = work / 'src/main.rs'
        bin_dir = self.tmp / 'bin'
        bin_dir.mkdir()
        wrapper = bin_dir / 'cargo'
        actual = shutil.which('cargo')
        wrapper.write_text('#!/bin/sh\nif [ "$1" = qa ]; then\n'
                           '  if [ -n "$GATE_SWAP_SOURCE" ]; then cp -p "$GATE_SWAP_SOURCE" src/main.rs; exit 17; fi\n'
                           '  shift\n  "%s" test --profile gate --no-run --locked >/dev/null || exit $?\n'
                           '  exec "%s" qa "$@"\nfi\nexec "%s" "$@"\n' % ((actual,) * 3))
        wrapper.chmod(0o755)
        target = self.tmp / 'warm-target'
        receipt = self.tmp / 'receipt.json'
        job = dict(GITHUB_REPOSITORY='owner/repo', GITHUB_WORKSPACE=str(work),
                   GITHUB_JOB='linux', GITHUB_RUN_ATTEMPT='1')

        def launch(run, **extra):
            env = clean_env(PATH=str(bin_dir) + os.pathsep + os.environ['PATH'],
                            **dict(job, GITHUB_RUN_ID=run), **extra)
            return run_helper(work, ['--target-dir', str(target), '--warm-job-target',
                                     '--receipt', str(receipt), 'cargo', 'qa', '--tier', 'release'], env)

        cold = launch('1')
        self.assertEqual(cold.returncode, 0, cold.stdout + cold.stderr)
        altered = self.tmp / 'altered'
        altered.write_text(FIXTURE_MAIN % 'new')
        old = source.stat()
        self.assertEqual(altered.stat().st_size, old.st_size)
        os.utime(altered, ns=(old.st_atime_ns, old.st_mtime_ns))
        failed = launch('2', GATE_SWAP_SOURCE=str(altered))
        self.assertEqual(failed.returncode, 17, failed.stdout + failed.stderr)
        row = launches(receipt)[-1]
        self.assertEqual(row['status'], 17)
        self.assertIn('warm build inputs changed during the gate', row['refusal'])
        owner = json.loads(Path(str(target) + '.owner.json').read_text())
        self.assertFalse(owner['warm_ready'])
        self.assertEqual(owner['status'], 17)

    @unittest.skipIf(WINDOWS, 'real Cargo fixture uses a POSIX shell wrapper')
    def test_r710g2_external_source_symlink_refuses_before_cargo(self):
        work = make_fixture(self.tmp)
        source = work / 'src/main.rs'
        outside = self.tmp / 'external.rs'
        outside.write_text(source.read_text())
        source.unlink()
        source.symlink_to(outside)
        git(work, 'add', '-A')
        git(work, 'commit', '-q', '-m', 'external source link')
        launch, target, receipt = self.real_warm_launch(work)
        marker = self.tmp / 'gate-marker'
        old = outside.stat()
        outside.write_text(FIXTURE_MAIN % 'new')
        os.utime(outside, ns=(old.st_atime_ns, old.st_mtime_ns))
        self.assertEqual(git(work, 'status', '--porcelain'), '')
        cold = launch('1', marker)
        self.assertEqual(cold.returncode, self.helper.REFUSED, cold.stdout + cold.stderr)
        self.assertIn('external source link', cold.stderr)
        self.assertFalse(marker.exists())
        self.assertFalse(target.exists() and list(target.iterdir()))
        self.assertFalse((self.tmp / 'cargo-calls').exists(), 'Cargo ran before the link refusal')

        # An internal source link is allowed, but its target's bytes must enter the digest.
        source.unlink()
        internal = work / 'src/linked.rs'
        internal.write_text(FIXTURE_MAIN % 'old')
        source.symlink_to('linked.rs')
        git(work, 'add', '-A')
        git(work, 'commit', '-q', '-m', 'internal source link')
        git(work, 'config', 'core.trustctime', 'false')
        stamp_ns = internal.stat().st_mtime_ns - 3600 * 10**9
        os.utime(internal, ns=(stamp_ns, stamp_ns))
        git(work, 'update-index', '--refresh')
        # A refused cold claim left an empty target behind, so use a fresh runner target.
        if target.exists():
            shutil.rmtree(target)
        cold = launch('2', marker)
        self.assertEqual(cold.returncode, 0, cold.stdout + cold.stderr)
        self.assertEqual(marker.read_text(), 'old')
        marker.unlink()
        old = internal.stat()
        internal.write_text(FIXTURE_MAIN % 'new')
        os.utime(internal, ns=(old.st_atime_ns, old.st_mtime_ns))
        self.assertEqual(git(work, 'status', '--porcelain'), '')
        denied = launch('3', marker)
        self.assertEqual(denied.returncode, self.helper.REFUSED, denied.stdout + denied.stderr)
        self.assertIn('source_digest', denied.stderr)
        self.assertFalse(marker.exists())
        self.assertEqual([r['mode'] for r in launches(receipt)][-1], 'first')

    @unittest.skipIf(WINDOWS, 'real Cargo fixture uses a POSIX shell wrapper')
    def test_r710g2_cargo_home_configuration_refuses_before_gate(self):
        work = make_fixture(self.tmp)
        home = self.tmp / 'cargo-home'
        home.mkdir()
        launch, target, receipt = self.real_warm_launch(work, home)
        marker = self.tmp / 'gate-marker'
        cold = launch('1', marker)
        self.assertEqual(cold.returncode, 0, cold.stdout + cold.stderr)
        self.assertEqual(marker.read_text(), 'old')
        cargo_calls = (self.tmp / 'cargo-calls').read_text()
        config = home / 'config.toml'
        for run, text in [('2', '[build]\nrustflags = ["--cfg", "changed_one"]\n'),
                          ('3', '[build]\nrustflags = ["--cfg", "changed_two"]\n')]:
            with self.subTest(run=run):
                before = config.stat() if config.exists() else None
                config.write_text(text)
                if before:
                    os.utime(config, ns=(before.st_atime_ns, before.st_mtime_ns))
                marker.unlink(missing_ok=True)
                denied = launch(run, marker)
                self.assertEqual(denied.returncode, self.helper.REFUSED, denied.stdout + denied.stderr)
                self.assertIn('cargo configuration', denied.stderr)
                self.assertFalse(marker.exists(), 'gate invoked after configuration changed')
                self.assertEqual((self.tmp / 'cargo-calls').read_text(), cargo_calls,
                                 'Cargo ran before the config refusal')
                self.assertEqual([r['mode'] for r in launches(receipt)][-1], 'first')
        config.unlink()
        # Cargo also accepts the older extensionless name, including under CARGO_HOME.
        legacy = home / 'config'
        legacy.write_text('[build]\nrustflags = ["--cfg", "legacy"]\n')
        denied = launch('4', marker)
        self.assertEqual(denied.returncode, self.helper.REFUSED, denied.stdout + denied.stderr)
        self.assertIn('cargo configuration', denied.stderr)
        self.assertEqual((self.tmp / 'cargo-calls').read_text(), cargo_calls)
        legacy.unlink()
        # Parent .cargo files are also in Cargo's search path, outside the Git checkout.
        parent_config = self.tmp / '.cargo/config.toml'
        parent_config.parent.mkdir()
        parent_config.write_text('[build]\nrustflags = ["--cfg", "parent"]\n')
        denied = launch('5', marker)
        self.assertEqual(denied.returncode, self.helper.REFUSED, denied.stdout + denied.stderr)
        self.assertIn('cargo configuration', denied.stderr)
        self.assertFalse(marker.exists())
        self.assertEqual((self.tmp / 'cargo-calls').read_text(), cargo_calls)
        self.assertTrue(json.loads(Path(str(target) + '.owner.json').read_text())['warm_ready'])

    def test_r710g_release_runners_opt_in_to_verified_warm_path(self):
        doc = yaml.safe_load((WORKFLOWS / 'gate.yml').read_text())
        for name, job in doc['jobs'].items():
            first = step_named(job, 'Release gate (Windows tier)' if name == 'windows' else 'Release gate')
            line = next(line for line in first['run'].splitlines() if 'gate_build.py --target-dir' in line)
            self.assertIn('--warm-job-target cargo qa --tier release', line, name)
            self.assertIn('gate-build-', first['run'])
            self.assertIn('GITHUB_SHA', first['run'])
            self.assertNotIn('GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB', first['run'])
        # The hosted standard-account runner has no cross-run target and retains its clean launch.
        inner = (ROOT / 'scripts/ci/windows_gate_inner.ps1').read_text()
        self.assertNotIn('--warm-job-target', inner)

    def test_r710g_warm_preserves_real_test_binary_listing_and_ignored_count(self):
        if WINDOWS:
            self.skipTest('the real-Cargo inventory fixture uses a POSIX shell wrapper; Windows runner pending')
        main = '''fn main() {}
#[cfg(test)] mod tests {
    #[test] fn passes() { assert!(true); }
    #[test] #[ignore] fn skipped() { panic!("ignored"); }
}
'''
        work = make_fixture(self.tmp, 'old', main + '// %s\n')
        # The wrapper only translates the fixture's qa entry to an unfiltered real Cargo test;
        # metadata, version and all compilation are still the installed Cargo and rustc.
        bin_dir = self.tmp / 'cargo-bin'
        bin_dir.mkdir()
        wrapper = bin_dir / 'cargo'
        wrapper.write_text('#!/bin/sh\nif [ "$1" = qa ]; then [ -z "$GATE_FIXTURE_MARKER" ] || touch "$GATE_FIXTURE_MARKER"; shift; exec "%s" test --profile gate -- --nocapture; fi\n'
                           'exec "%s" "$@"\n' % ((shutil.which('cargo'),) * 2))
        wrapper.chmod(0o755)
        target = self.tmp / 'test-target'
        receipt = self.tmp / 'test-receipt.json'
        job = dict(GITHUB_REPOSITORY='owner/repo', GITHUB_WORKSPACE=str(work), GITHUB_JOB='linux',
                   GITHUB_RUN_ID='10', GITHUB_RUN_ATTEMPT='1')

        def launch(run):
            return run_helper(work, ['--target-dir', str(target), '--warm-job-target', '--receipt', str(receipt),
                                     'cargo', 'qa', '--tier', 'release'],
                              clean_env(PATH=str(bin_dir) + os.pathsep + os.environ['PATH'],
                                        **dict(job, GITHUB_RUN_ID=run)))

        cold_start = time.monotonic()
        cold = launch('10')
        cold_secs = time.monotonic() - cold_start
        self.assertEqual(cold.returncode, 0, cold.stdout + cold.stderr)
        self.assertTrue(json.loads(Path(str(target) + '.owner.json').read_text())['warm_ready'], cold.stderr)
        binaries = list((target / 'gate' / 'deps').glob('qa_gate-*' + EXE))
        binaries = [p for p in binaries if p.is_file() and os.access(p, os.X_OK)]
        self.assertEqual(len(binaries), 1, binaries)
        binary = binaries[0]
        before = (binary.stat().st_ino, binary.stat().st_mtime_ns)
        cold_list = subprocess.run([str(binary), '--list'], cwd=work, capture_output=True, text=True, check=True)
        self.assertIn('tests::passes: test', cold_list.stdout)
        self.assertIn('tests::skipped: test', cold_list.stdout)
        self.assertIn('1 passed; 0 failed; 1 ignored', cold.stdout)
        warm_start = time.monotonic()
        warm = launch('11')
        warm_secs = time.monotonic() - warm_start
        self.assertEqual(warm.returncode, 0, warm.stdout + warm.stderr)
        warm_list = subprocess.run([str(binary), '--list'], cwd=work, capture_output=True, text=True, check=True)
        self.assertEqual(warm_list.stdout, cold_list.stdout)
        self.assertEqual((binary.stat().st_ino, binary.stat().st_mtime_ns), before)
        self.assertIn('1 passed; 0 failed; 1 ignored', warm.stdout)

        owner = Path(str(target) + '.owner.json')
        saved = json.loads(owner.read_text())
        inventory = saved['test_inventory']
        self.assertEqual(len(inventory), 1)
        self.assertIn('tests::passes: test', inventory[0]['listing'])
        self.assertIn('tests::skipped: test', inventory[0]['listing'])
        self.assertIn('tests::skipped: test', inventory[0]['ignored_listing'])
        self.assertEqual(inventory[0]['count'], 2)
        self.assertEqual(inventory[0]['ignored_count'], 1)
        self.assertEqual(saved['test_inventory_count'], len(inventory))
        print('fixture inventory: %d binary, %d tests, %d ignored; cold %.3f s, warm %.3f s'
              % (len(inventory), inventory[0]['count'], inventory[0]['ignored_count'], cold_secs, warm_secs),
              file=sys.stderr)
        for changed in ('listing', 'count', 'ignored_listing', 'ignored_count'):
            with self.subTest(changed=changed):
                altered = json.loads(json.dumps(saved))
                altered['test_inventory'][0][changed] = (altered['test_inventory'][0][changed] + 1
                                                         if 'count' in changed else 'mismatch\n')
                altered['test_inventory_sha256'] = self.helper.inventory_digest(altered['test_inventory'])
                owner.write_text(json.dumps(altered))
                owner.chmod(0o600)
                marker = work / 'gate-marker'
                marker.unlink(missing_ok=True)
                denied = run_helper(work, ['--target-dir', str(target), '--warm-job-target',
                                           '--receipt', str(receipt), 'cargo', 'qa', '--tier', 'release'],
                                    clean_env(PATH=str(bin_dir) + os.pathsep + os.environ['PATH'],
                                              GATE_FIXTURE_MARKER=str(marker),
                                              **dict(job, GITHUB_RUN_ID='12')))
                self.assertEqual(denied.returncode, self.helper.REFUSED, denied.stdout + denied.stderr)
                self.assertIn('inventory', denied.stderr)
                self.assertFalse(marker.exists(), 'the gate command launched')
        owner.write_text(json.dumps(dict(saved, test_inventory=[])))
        owner.chmod(0o600)
        denied = launch('12')
        self.assertEqual(denied.returncode, self.helper.REFUSED, denied.stdout + denied.stderr)
        self.assertIn('inventory', denied.stderr)
        owner.write_text(json.dumps(saved))
        owner.chmod(0o600)
        owner.unlink()
        denied = launch('13')
        self.assertEqual(denied.returncode, self.helper.REFUSED, denied.stdout + denied.stderr)

    def test_r710g_warm_refuses_changed_toolchain_and_nonprivate_record(self):
        stand = StandIn(self.tmp / 'stand')
        target = self.tmp / 'warm'
        receipt = self.tmp / 'receipt.json'

        def launch(**extra):
            return run_helper(stand.work, ['--target-dir', str(target), '--warm-job-target', '--receipt',
                                           str(receipt), 'cargo', 'qa', '--tier', 'release'], stand.env(**extra))

        self.assertEqual(launch().returncode, 0)
        calls = len(stand.launched())
        changed = launch(FAKE_RUSTC_VERSION='9.9.9')
        self.assertEqual(changed.returncode, self.helper.REFUSED, changed.stderr)
        self.assertIn('toolchain', changed.stderr)
        self.assertEqual(len(stand.launched()), calls)
        if not WINDOWS:
            owner = Path(str(target) + '.owner.json')
            owner.chmod(0o644)
            changed = launch()
            self.assertEqual(changed.returncode, self.helper.REFUSED, changed.stderr)
            self.assertIn('not owned privately', changed.stderr)
            self.assertEqual(len(stand.launched()), calls)

    def test_r710g_verified_warm_real_cargo_inventory_and_refusals(self):
        work = make_fixture(self.tmp, 'old')
        git(work, 'config', 'core.trustctime', 'false')
        source = work / 'src/main.rs'
        stamp_ns = source.stat().st_mtime_ns - 3600 * 10**9
        os.utime(source, ns=(stamp_ns, stamp_ns))
        git(work, 'update-index', '--refresh')
        target = self.tmp / 'warm-target'
        receipt = self.tmp / 'receipt.json'
        job = dict(GITHUB_REPOSITORY='owner/repo', GITHUB_WORKSPACE=str(work), GITHUB_RUN_ID='7',
                   GITHUB_RUN_ATTEMPT='1', GITHUB_JOB='linux')
        if WINDOWS:
            self.skipTest('real Cargo inventory fixture uses a POSIX shell wrapper; Windows runner pending')
        # Model qa-gate's test discovery as part of the gate command, not before the gate clock.
        bin_dir = self.tmp / 'cargo-bin'
        bin_dir.mkdir()
        wrapper = bin_dir / 'cargo'
        actual_cargo = shutil.which('cargo')
        wrapper.write_text('#!/bin/sh\nif [ "$1" = qa ]; then shift; "%s" test --profile gate --no-run --locked >/dev/null || exit $?; exec "%s" qa "$@"; fi\nexec "%s" "$@"\n'
                           % ((actual_cargo,) * 3))
        wrapper.chmod(0o755)
        path = str(bin_dir) + os.pathsep + os.environ['PATH']
        env = clean_env(PATH=path, **job)

        def launch(environment=env, command=None, signed=False):
            return run_helper(work, ['--target-dir', str(target), '--warm-job-target']
                              + (['--signed-build'] if signed else []) + ['--receipt', str(receipt)]
                              + (command or ['cargo', 'qa', '--tier', 'release']), environment)

        cold = launch()
        self.assertEqual(cold.returncode, 0, cold.stdout + cold.stderr)
        exe = target / 'gate' / ('qa-gate' + EXE)

        def built():
            # The build-dir originals show whether a launch rebuilt the gate (the bin and its test
            # harness). Cargo 1.99 copies the uplifted gate/qa-gate afresh on every macOS run, even
            # a no-op one, so its file number changes there without a rebuild (rust-lang/cargo#17467).
            found = sorted((p.name, p.stat().st_ino, p.stat().st_mtime_ns)
                           for p in (target / 'gate' / 'deps').glob('qa_gate-*') if p.suffix in ('', '.exe'))
            self.assertTrue(found)
            return found

        first = built()
        cold_list = subprocess.run([str(exe), '--list'], cwd=work, capture_output=True, text=True, check=True)
        warm_env = clean_env(PATH=path, **dict(job, GITHUB_RUN_ID='8'))
        warm = launch(warm_env)
        self.assertEqual(warm.returncode, 0, warm.stdout + warm.stderr)
        self.assertEqual(built(), first)
        changed_scratch = launch(warm_env, ['cargo', 'qa', '--tier', 'release', '--tmp-root', str(self.tmp / 'scratch'),
                                            '--budget-secs', '90', '--ceiling-secs', '120'])
        self.assertEqual(changed_scratch.returncode, 0, changed_scratch.stdout + changed_scratch.stderr)
        self.assertEqual(built(), first)
        warm_list = subprocess.run([str(exe), '--list'], cwd=work, capture_output=True, text=True, check=True)
        self.assertEqual(cold_list.stdout, warm_list.stdout)
        self.assertEqual([r['mode'] for r in launches(receipt)], ['warm-cold', 'warm-reuse', 'warm-reuse'])

        def refused(why, environment=warm_env, command=None, signed=False):
            before = (exe.stat().st_ino, exe.stat().st_mtime_ns) if exe.exists() else None
            out = launch(environment, command, signed)
            self.assertEqual(out.returncode, self.helper.REFUSED, out.stdout + out.stderr)
            self.assertIn(why, out.stderr)
            self.assertNotIn('behavior=', out.stdout)
            self.assertEqual((exe.stat().st_ino, exe.stat().st_mtime_ns) if exe.exists() else None, before)

        old = source.read_text()
        stamp = source.stat()
        source.write_text(FIXTURE_MAIN % 'new')
        os.utime(source, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
        refused('source_digest')
        source.write_text(old)
        os.utime(source, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
        lock = work / 'Cargo.lock'
        original_lock = lock.read_text()
        lock.write_text(original_lock + '# changed\n')
        refused('checkout')
        lock.write_text(original_lock)
        if not WINDOWS:
            alternate = self.tmp / 'alternate-bin'
            alternate.mkdir()
            alternate_rustc = alternate / 'rustc'
            alternate_rustc.write_text('#!/bin/sh\nexec "%s" "$@"\n' % shutil.which('rustc'))
            alternate_rustc.chmod(0o755)
            refused('toolchain', clean_env(PATH=str(alternate) + os.pathsep + path,
                                           **dict(job, GITHUB_RUN_ID='8')))
        refused('build_env', clean_env(PATH=path, RUSTFLAGS='-C debuginfo=0', **dict(job, GITHUB_RUN_ID='8')))
        refused('selection', command=['cargo', 'qa', '--tier', 'release', '--only', 'cli'])
        refused('job', clean_env(PATH=path, **dict(job, GITHUB_RUN_ID='8', GITHUB_JOB='macos')))
        refused('clean-only', signed=True)
        signed_target = self.tmp / 'signed-clean'
        signed_run = run_helper(work, ['--target-dir', str(signed_target), '--signed-build', '--receipt',
                                       str(receipt), 'cargo', 'qa', '--tier', 'release'], warm_env)
        self.assertEqual(signed_run.returncode, 0, signed_run.stdout + signed_run.stderr)
        self.assertNotEqual((signed_target / 'gate' / ('qa-gate' + EXE)).stat().st_ino, exe.stat().st_ino)
        owner = Path(str(target) + '.owner.json')
        original_owner = owner.read_text()
        owner.write_text('broken')
        refused('ownership record')
        owner.write_text(original_owner)
        owner.chmod(0o600)
        owner.unlink()
        refused('ownership record')
        owner.write_text(original_owner)
        owner.chmod(0o600)
        artifact = exe.read_bytes()
        exe.write_bytes(artifact + b'x')
        refused('artifacts')
        exe.write_bytes(artifact)
        # A replaced inode is refused even when its contents and name match.
        replacement = exe.with_name('replacement')
        replacement.write_bytes(artifact)
        os.replace(replacement, exe)
        refused('artifacts')
        aside = self.tmp / 'aside'
        target.rename(aside)
        target.mkdir()
        refused('replaced')
        target.rmdir()
        aside.rename(target)
        target.rename(aside)
        if WINDOWS:
            import _winapi
            _winapi.CreateJunction(str(aside), str(target))
        else:
            os.symlink(aside, target)
        refused('plain directory')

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
        job_target = {'linux': '"$GATE_TARGET"', 'macos': '"$GATE_TARGET"', 'windows': '$env:GATE_TARGET'}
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
                    targets.append(re.search(r'--target-dir (\S+)(?: --prune-warm-targets)?( --(?:retry-job-target|warm-job-target))? cargo qa', line).groups())
                gate, retry = (step_named(job, 'Release gate (Windows tier)' if name == 'windows' else 'Release gate'),
                               step_named(job, 'Retry failed binaries once'))
                # A commit has one stable target per logical runner job; the retry checks the same target.
                self.assertEqual(targets, [('$target' if name == 'windows' else '"$target"', ' --warm-job-target'),
                                           (job_target[name], ' --retry-job-target')])
                lines = [l.strip() for l in gate['run'].splitlines()]
                setting = next(i for i, l in enumerate(lines) if l.startswith(('target=', '$target =')))
                for word in ('CARGO_HOME', 'GITHUB_JOB', 'GITHUB_SHA', 'gate-build-'):
                    self.assertIn(word, lines[setting])
                keep = next(i for i, l in enumerate(lines) if 'GATE_TARGET=$target' in l and 'GITHUB_ENV' in l)
                self.assertLess(setting, keep)
                self.assertLess(keep, next(i for i, l in enumerate(lines) if 'cargo qa' in l))
                self.assertNotIn('-retry', gate['run'].replace('--retry-', ''))
                self.assertNotIn('gate-build-', retry['run'])
                self.assertNotIn('target=', retry['run'])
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
                                ('CARGO_BUILD_BUILD_DIR', 'elsewhere'),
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

        # Each first launch gets a new empty target; a failed one's retry reuses that target and makes no
        # other; the gate's status passes through.
        for status, target in ((0, 'first'), (1, 'failing'), (30, 'ceiling')):
            with self.subTest(status=status):
                out = launch(self.tmp / 'runs' / target, stand.env(FAKE_STATUS=str(status), FAKE_FAILED='rdy-qa/test/io'))
                self.assertEqual(out.returncode, status, out.stderr)
                if target == 'failing':
                    out = run_helper(stand.work, ['--target-dir', str(self.tmp / 'runs' / target), '--retry-job-target',
                                                  '--receipt', str(receipt), 'cargo', 'qa', '--tier', 'release',
                                                  '--retry-failed', 'target/qa/report.json'], stand.env(FAKE_STATUS='0'))
                    self.assertEqual(out.returncode, 0, out.stderr)
        runs = stand.launched()
        self.assertEqual([Path(r['target']).name for r in runs], ['first', 'failing', 'failing', 'ceiling'])
        self.assertEqual(sorted(p.name for p in (self.tmp / 'runs').iterdir() if p.is_dir()),
                         ['ceiling', 'failing', 'first'])
        for row in runs:
            self.assertEqual((row['wrapper'], row['workspace_wrapper']), ('', ''))
        rows = launches(receipt)
        self.assertEqual([(row['mode'], row['status']) for row in rows if row['refusal'] is None],
                         [('first', 0), ('first', 1), ('retry', 0), ('first', 30)])
        self.assertEqual(len([row for row in rows if row['refusal'] is not None]), 12)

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

        # The helper passes every argument to `cargo qa` unchanged and in order: the first launch's, and
        # its retry's, which reuses the first launch's target through the checked mode.
        stand = StandIn(self.tmp / 'stand')
        command = ['cargo', 'qa', '--tier', 'release', '--platform-tier', 'windows', '--budget-secs', '17',
                   '--require-all', '--tmp-root', 'a b']
        retry = command + ['--retry-failed', 'target/qa/report.json', '--flake-links', 'x=https://example.invalid/1']
        receipt = self.tmp / 'receipt.json'
        out = run_helper(stand.work, ['--target-dir', str(self.tmp / 't'), '--receipt', str(receipt)] + command,
                         stand.env(FAKE_STATUS='1', FAKE_FAILED='rdy-qa/test/cli'))
        self.assertEqual(out.returncode, 1, out.stderr)
        out = run_helper(stand.work, ['--target-dir', str(self.tmp / 't'), '--retry-job-target',
                                      '--receipt', str(receipt)] + retry, stand.env())
        self.assertEqual(out.returncode, 0, out.stderr)
        first, again = stand.launched()
        self.assertEqual((first['args'], again['args']), (command[1:], retry[1:]))
        self.assertEqual(first['target'], again['target'])
        row, retried = launches(receipt)
        self.assertEqual((row['command'], retried['command']), (command, retry))
        self.assertEqual(retried['retried_binaries'], ['rdy-qa/test/cli'])
        # a retry's arguments never run in a new target: --retry-failed needs the checked mode
        out = run_helper(stand.work, ['--target-dir', str(self.tmp / 't2'), '--receipt', str(receipt)] + retry,
                         stand.env())
        self.assertEqual(out.returncode, self.helper.REFUSED, out.stderr)
        self.assertIn('--retry-job-target', out.stderr)
        self.assertFalse((self.tmp / 't2').exists())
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
        self.assertEqual(len(stand.launched()), 2)

        # The receipt never sits inside the compiled outputs.
        target = self.tmp / 'own'
        out = run_helper(stand.work, ['--target-dir', str(target), '--receipt', str(target / 'qa/gate-launch.json'),
                                      'cargo', 'qa'], stand.env())
        self.assertEqual(out.returncode, self.helper.REFUSED, out.stderr)
        self.assertEqual(len(stand.launched()), 2)

        # In a real build the gate is the normal executable in the profile directory, not a test harness.
        self.assertIsNotNone(shutil.which('cargo'), 'the fixture needs cargo on PATH')
        work = make_fixture(self.tmp / 'real', 'new')
        fresh = self.tmp / 'real-target'
        out = run_helper(work, ['--target-dir', str(fresh), '--receipt', str(receipt), 'cargo', 'qa'], clean_env())
        self.assertEqual(out.returncode, 0, out.stdout + out.stderr)
        exe = Path(re.search(r'^exe=(.*)$', out.stdout, re.M).group(1).strip())
        self.assertEqual(exe, Path(os.path.realpath(fresh)) / 'gate' / ('qa-gate' + EXE))


    def test_r700g_retry_reuses_only_this_jobs_first_target(self):
        # A real Cargo fixture: the first launch builds in a new target and fails one binary; its one retry
        # runs in that same target, with no second directory and no second claim, and reads the failed
        # binary from the first report. A same-length source change with its old mtime restored, which
        # Git's stat cache misses, refuses the retry before Cargo runs.
        self.assertIsNotNone(shutil.which('cargo'), 'the fixture needs cargo on PATH')
        work = make_fixture(self.tmp, 'old', RETRY_MAIN)
        git(work, 'config', 'core.trustctime', 'false')
        # The source is older than the index, so Git trusts its stat cache and does not reread a file whose
        # size and mtime match (a file as new as the index is racily clean, and Git reads its content).
        source = work / 'src/main.rs'
        stamp = source.stat().st_mtime_ns - 3600 * 10**9
        os.utime(source, ns=(stamp, stamp))
        git(work, 'update-index', '--refresh')
        temp = self.tmp / 'runner-temp'
        temp.mkdir()
        target = temp / 'gate-build-7-1-linux'
        owner_file = Path(str(Path(os.path.realpath(temp)) / target.name) + '.owner.json')
        receipt = self.tmp / 'qa/gate-launch.json'
        job = dict(GITHUB_REPOSITORY='owner/repo', GITHUB_WORKSPACE=str(work), GITHUB_RUN_ID='7',
                   GITHUB_RUN_ATTEMPT='1', GITHUB_JOB='linux')
        env = clean_env(**job)
        first = ['cargo', 'qa', '--tier', 'release', '--budget-secs', '100', '--require-all']
        retry = ['cargo', 'qa', '--tier', 'release', '--budget-secs', '40', '--require-all',
                 '--retry-failed', 'target/qa/report.json']

        def again(env=env, command=retry, where=target):
            return run_helper(work, ['--target-dir', str(where), '--retry-job-target', '--receipt', str(receipt)]
                              + command, env)

        out = run_helper(work, ['--target-dir', str(target), '--receipt', str(receipt)] + first, env)
        self.assertEqual(out.returncode, 1, out.stdout + out.stderr)
        self.assertIn('behavior=old', out.stdout)
        owner = json.loads(owner_file.read_text())
        self.assertEqual((owner['state'], owner['status'], owner['retries']), ('completed', 1, 0))
        self.assertEqual(owner['job'], job)
        self.assertTrue(owner['report_sha256'])
        built = listing(target)
        self.assertTrue(built)
        claimed = sorted(os.listdir(temp))
        self.assertEqual(claimed, [target.name, owner_file.name])
        # the retry takes its target's lock file beside it
        claimed = sorted(claimed + [target.name + '.lock'])

        def refused(out, why):
            self.assertEqual(out.returncode, self.helper.REFUSED, out.stdout + out.stderr)
            self.assertIn(why, out.stderr)
            self.assertNotIn('behavior=', out.stdout)
            self.assertEqual(listing(target), built)
            self.assertEqual(sorted(os.listdir(temp)), claimed)
            self.assertEqual(json.loads(owner_file.read_text()), owner)

        # A same-length source change with the earlier mtime restored: Git still calls the checkout clean,
        # and the content digest refuses the retry.
        old_stat, old_text = source.stat(), source.read_text()
        source.write_text(RETRY_MAIN % 'new')
        self.assertEqual(source.stat().st_size, old_stat.st_size)
        os.utime(source, ns=(old_stat.st_atime_ns, old_stat.st_mtime_ns))
        self.assertEqual(git(work, 'status', '--porcelain', '--untracked-files=no'), '')
        refused(again(), 'source_digest')
        source.write_text(old_text)
        os.utime(source, ns=(old_stat.st_atime_ns, old_stat.st_mtime_ns))
        # A new untracked file is a source input too.
        (work / 'src/extra.rs').write_text('// new\n')
        refused(again(), 'source_digest')
        (work / 'src/extra.rs').unlink()
        # Another run, attempt or job.
        for name, value in (('GITHUB_RUN_ID', '8'), ('GITHUB_RUN_ATTEMPT', '2'), ('GITHUB_JOB', 'macos'),
                            ('GITHUB_REPOSITORY', 'other/repo')):
            with self.subTest(job=name):
                refused(again(clean_env(**dict(job, **{name: value}))), 'job')
        # Other flags or another selection.
        refused(again(clean_env(RUSTFLAGS='-C debuginfo=0', **job)), 'build_env')
        refused(again(command=retry[:3] + ['--platform-tier', 'windows'] + retry[3:]), 'selection')
        # Another report, or a changed one.
        refused(again(command=retry[:-1] + [str(self.tmp / 'qa/report.json')]), 'report')
        report = work / 'target/qa/report.json'
        report_text = report.read_text()
        report.write_text(report_text.replace('io_more', 'io_moor'))
        refused(again(), 'not the one the first launch wrote')
        report.write_text(report_text)
        # A replaced target directory at the same path.
        aside = temp / 'aside'
        os.rename(target, aside)
        target.mkdir()
        refused_replaced = again()
        self.assertEqual(refused_replaced.returncode, self.helper.REFUSED, refused_replaced.stderr)
        self.assertIn('replaced', refused_replaced.stderr)
        target.rmdir()
        os.rename(aside, target)
        # No retry without the failed binaries' report, and none without the record.
        refused(again(command=retry[:-2]), '--retry-failed')
        os.rename(owner_file, str(owner_file) + '.away')
        out = again()
        self.assertEqual(out.returncode, self.helper.REFUSED, out.stderr)
        self.assertIn('no job-ownership record', out.stderr)
        os.rename(str(owner_file) + '.away', owner_file)

        # The one retry: the same target, the same executable, the first report's failed binary.
        out = again()
        self.assertEqual(out.returncode, 0, out.stdout + out.stderr)
        self.assertIn('behavior=old', out.stdout)
        self.assertIn('retried={"failed_binaries": ["rdy-qa/test/io_more"]}', out.stdout)
        exe = Path(re.search(r'^exe=(.*)$', out.stdout, re.M).group(1).strip())
        self.assertEqual(exe, Path(os.path.realpath(target)) / 'gate' / ('qa-gate' + EXE))
        self.assertEqual(sorted(os.listdir(temp)), claimed)
        done = json.loads(owner_file.read_text())
        self.assertEqual((done['state'], done['retries'], done['retry_status']), ('retried', 1, 0))
        rows = [row for row in launches(receipt) if row['refusal'] is None]
        self.assertEqual([row['mode'] for row in rows], ['first', 'retry'])
        self.assertEqual(rows[0]['target_identity'], rows[1]['target_identity'])
        self.assertEqual(rows[1]['retried_binaries'], ['rdy-qa/test/io_more'])
        self.assertEqual({row['owner_record'] for row in rows}, {str(owner_file)})
        # A second retry is refused, and never falls back to a new target.
        out = again()
        self.assertEqual(out.returncode, self.helper.REFUSED, out.stderr)
        self.assertIn('retries', out.stderr)
        self.assertNotIn('behavior=', out.stdout)
        self.assertEqual(sorted(os.listdir(temp)), claimed)

        # Mocked controls for the other refusals: another toolchain, another workspace, a first launch that
        # passed or named no failed binary, and a record that could not be written.
        stand = StandIn(self.tmp / 'stand')
        sreceipt = self.tmp / 'stand-receipt.json'

        def stand_first(name, **extra):
            where = self.tmp / 'stand-runs' / name
            out = run_helper(stand.work, ['--target-dir', str(where), '--receipt', str(sreceipt), 'cargo', 'qa',
                                          '--tier', 'release'], stand.env(**extra))
            return where, out

        def stand_retry(where, cwd=None, **extra):
            return run_helper(cwd or stand.work, ['--target-dir', str(where), '--retry-job-target', '--receipt',
                                                  str(sreceipt), 'cargo', 'qa', '--tier', 'release',
                                                  '--retry-failed', 'target/qa/report.json'], stand.env(**extra))

        where, out = stand_first('toolchain', FAKE_STATUS='1', FAKE_FAILED='rdy-qa/test/io')
        self.assertEqual(out.returncode, 1, out.stderr)
        launched = len(stand.launched())
        out = stand_retry(where, FAKE_RUSTC_VERSION='9.9.9')
        self.assertEqual(out.returncode, self.helper.REFUSED, out.stderr)
        self.assertIn('toolchain', out.stderr)
        other = self.tmp / 'stand-other'
        shutil.copytree(stand.work, other)
        out = stand_retry(where, cwd=other)
        self.assertEqual(out.returncode, self.helper.REFUSED, out.stderr)
        self.assertIn('workspace', out.stderr)
        self.assertEqual(len(stand.launched()), launched)
        for name, extra, why in (('passed', dict(FAKE_STATUS='0', FAKE_FAILED='rdy-qa/test/io'), 'only a failed launch'),
                                 ('none', dict(FAKE_STATUS='1', FAKE_FAILED=''), 'names no failed binary')):
            with self.subTest(first=name):
                where, out = stand_first(name, **extra)
                launched = len(stand.launched())
                out = stand_retry(where)
                self.assertEqual(out.returncode, self.helper.REFUSED, out.stderr)
                self.assertIn(why, out.stderr)
                self.assertEqual(len(stand.launched()), launched)
        # A record that cannot be written: the gate still runs, and its retry is refused.
        args = self.helper.parse(['--target-dir', str(self.tmp / 'stand-runs' / 'unrecorded'), '--receipt',
                                  str(sreceipt), 'cargo', 'qa', '--tier', 'release'])
        real = self.helper.write_owner

        def failing(path, record, create):
            if create:
                raise OSError('disk full')
            return real(path, record, create)

        self.helper.write_owner = failing
        try:
            status = self.helper.launch(args, env=stand.env(FAKE_STATUS='1', FAKE_FAILED='rdy-qa/test/io'),
                                        cwd=str(stand.work))
        finally:
            self.helper.write_owner = real
        self.assertEqual(status, 1)
        launched = len(stand.launched())
        out = stand_retry(self.tmp / 'stand-runs' / 'unrecorded')
        self.assertEqual(out.returncode, self.helper.REFUSED, out.stderr)
        self.assertIn('no job-ownership record', out.stderr)
        self.assertEqual(len(stand.launched()), launched)


def sha(n):
    return '%040x' % n


class PruneWarmTargets(unittest.TestCase):
    """--prune-warm-targets retires old inactive warm targets of the current job, beside the current one."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix='gate-prune-'))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.helper = load_helper()
        self.root = self.tmp / 'cargo-home'
        self.root.mkdir()
        self.now = time.time_ns()
        self.locks = []
        self.addCleanup(lambda: [os.close(fd) for fd in self.locks])

    def make(self, job, n, age, state='completed', owner='record', mtime=True):
        """A synthetic warm target; `age` is in seconds before now (a larger age is older)."""
        path = self.root / ('gate-build-%s-%s' % (job, sha(n)))
        path.mkdir()
        (path / 'artifact').write_text('built')
        record = Path(str(path) + '.owner.json')
        if owner == 'record':
            record.write_text(json.dumps({'schema': 1, 'state': state, 'status': 0}))
        elif owner == 'malformed':
            record.write_text('{not json')
        if mtime:
            when = self.now - age * 10 ** 9
            for item in (path, record):
                if item.exists():
                    os.utime(item, ns=(when, when))
        return path

    def prune(self, current, **kw):
        return self.helper.prune_warm_targets(str(current), **kw)

    def names(self, job='linux'):
        return sorted(p.name for p in self.root.iterdir() if p.is_dir() and p.name.startswith('gate-build-%s-' % job))

    def lock(self, path):
        fd = self.helper.try_lock(str(path) + '.lock')
        self.assertIsNotNone(fd)
        self.locks.append(fd)

    def test_keeps_newest_three_and_current_and_retires_the_rest(self):
        current = self.make('linux', 100, age=9000)  # the oldest of all, and still kept
        others = [self.make('linux', n, age=age) for n, age in ((1, 10), (2, 20), (3, 30), (4, 40), (5, 50))]
        summary = self.prune(current)
        self.assertEqual(sorted(summary['retired']), sorted(p.name for p in others[3:]))
        self.assertEqual(self.names(), sorted(p.name for p in [current] + others[:3]))
        for gone in others[3:]:
            self.assertFalse(Path(str(gone) + '.owner.json').exists())
            self.assertFalse(Path(str(gone) + '.lock').exists())
        for kept in [current] + others[:3]:
            self.assertTrue(Path(str(kept) + '.owner.json').exists())
        self.assertEqual(summary['errors'], [])
        self.assertEqual(self.prune(current)['retired'], [])

    def test_ties_in_age_retire_the_same_lowest_names(self):
        current = self.make('linux', 100, age=0)
        for n in range(1, 6):
            self.make('linux', n, age=500)
        summary = self.prune(current)
        self.assertEqual(sorted(summary['retired']), ['gate-build-linux-%s' % sha(n) for n in (1, 2)])
        self.assertEqual(len(self.names()), 4)

    def test_exact_job_isolation_and_unrelated_entries(self):
        current = self.make('linux', 100, age=0)
        for n in range(1, 6):
            self.make('linux', n, age=100 + n)
        # another job, and a job whose name begins with this one's, keep everything
        for job in ('macos', 'linux-2', 'linux-dead'):
            for n in range(1, 6):
                self.make(job, n, age=1000 + n)
        unrelated = [self.root / 'gate-build-linux-notes', self.root / ('gate-build-linux-%s-x' % sha(1)),
                     self.root / ('gate-build-linux-%s' % sha(1)).replace('gate-build', 'other-build'),
                     self.root / ('gate-build-linux-%s.owner.json.bak' % sha(9)),
                     self.root / ('gate-build-LINUX-%s' % sha(9).upper())]
        for item in unrelated:
            item.mkdir()
            (item / 'keep').write_text('x')
        summary = self.prune(current)
        self.assertEqual(len(summary['retired']), 2)
        for job in ('macos', 'linux-2', 'linux-dead'):
            self.assertEqual(len(self.names(job)), 5, job)
        for item in unrelated:
            self.assertTrue((item / 'keep').exists(), item)

    def test_skips_locked_active_retrying_malformed_and_ownerless_and_goes_on(self):
        current = self.make('linux', 100, age=0)
        for n, age in ((1, 10), (2, 20), (3, 30)):
            self.make('linux', n, age=age)
        locked = self.make('linux', 11, age=1000)
        self.lock(locked)
        skipped = {
            locked.name: 'lock',
            self.make('linux', 12, age=1100, state='claimed').name: 'claimed',
            self.make('linux', 13, age=1200, state='retrying').name: 'retrying',
            self.make('linux', 14, age=1300, owner='malformed').name: 'malformed',
            self.make('linux', 15, age=1400, owner=None).name: 'ownerless',
            self.make('linux', 16, age=1500, state='unknown').name: 'unknown',
        }
        eligible = [self.make('linux', 21, age=2000).name, self.make('linux', 22, age=2100, state='retried').name]
        summary = self.prune(current)
        self.assertEqual(sorted(summary['retired']), sorted(eligible))
        self.assertEqual(sorted(e['name'] for e in summary['skipped']), sorted(skipped))
        for name in skipped:
            self.assertTrue((self.root / name / 'artifact').exists(), name)
        for name in eligible:
            self.assertFalse((self.root / name).exists())

    @unittest.skipIf(WINDOWS, 'symbolic links need a privilege on Windows')
    def test_refuses_links_without_touching_what_they_name(self):
        current = self.make('linux', 100, age=0)
        for n in range(1, 4):
            self.make('linux', n, age=10 * n)
        outside = self.tmp / 'outside'
        outside.mkdir()
        (outside / 'precious').write_text('x')
        (self.root / ('gate-build-linux-%s' % sha(50))).symlink_to(outside, target_is_directory=True)
        os.symlink(outside, str(self.root / ('gate-build-linux-%s' % sha(50))) + '.owner.json')
        # a real target whose owner record is a link
        linked_owner = self.make('linux', 51, age=3000, owner=None)
        valid = outside / 'valid-record.json'  # a terminal record that would retire the target if followed
        valid.write_text('{"schema": 1, "state": "completed"}')
        Path(str(linked_owner) + '.owner.json').symlink_to(valid)
        when = self.now - 3000 * 10 ** 9
        os.utime(str(linked_owner) + '.owner.json', ns=(when, when), follow_symlinks=False)
        # a real old target that is eligible
        old = self.make('linux', 52, age=4000)
        summary = self.prune(current)
        self.assertEqual(summary['retired'], [old.name])
        self.assertTrue((outside / 'precious').read_text() == 'x')
        self.assertTrue((linked_owner / 'artifact').exists())
        self.assertTrue(os.path.islink(str(linked_owner) + '.owner.json'))
        self.assertEqual(valid.read_text(), '{"schema": 1, "state": "completed"}')
        self.assertTrue(os.path.islink(self.root / ('gate-build-linux-%s' % sha(50))))
        self.assertEqual(sorted(e['name'] for e in summary['skipped']),
                         sorted(['gate-build-linux-%s' % sha(50), linked_owner.name]))
        # a linked root refuses everything
        link = self.tmp / 'linked-home'
        link.symlink_to(self.root, target_is_directory=True)
        summary = self.helper.prune_warm_targets(str(link / current.name))
        self.assertEqual(summary['retired'], [])
        self.assertTrue(summary['errors'])

    def test_retires_at_most_four_and_never_starves_behind_locked_entries(self):
        current = self.make('linux', 100, age=0)
        for n in range(1, 4):
            self.make('linux', n, age=n)
        oldest = [self.make('linux', 30 + n, age=5000 - n) for n in range(3)]  # the three oldest
        for path in oldest:
            self.lock(path)
        rest = [self.make('linux', 40 + n, age=1000 + n) for n in range(10)]
        retired = []
        for _ in range(4):
            summary = self.prune(current)
            self.assertLessEqual(len(summary['retired']), 4)
            retired += summary['retired']
        self.assertEqual(sorted(retired), sorted(p.name for p in rest))
        self.assertEqual(self.prune(current)['retired'], [])
        self.assertEqual(len(self.names()), 1 + 3 + 3)
        self.assertEqual(self.prune(current)['remaining'], 0)

    def test_first_run_stops_at_four_and_reports_the_rest(self):
        current = self.make('linux', 100, age=0)
        for n in range(1, 4):
            self.make('linux', n, age=n)
        for n in range(10):
            self.make('linux', 40 + n, age=1000 + n)
        summary = self.prune(current)
        self.assertEqual(len(summary['retired']), 4)
        self.assertEqual(summary['remaining'], 6)
        # the oldest four went first
        self.assertEqual(sorted(summary['retired']), ['gate-build-linux-%s' % sha(40 + n) for n in range(6, 10)])

    def test_partial_failure_leaves_the_record_and_a_rerun_finishes(self):
        current = self.make('linux', 100, age=0)
        for n in range(1, 4):
            self.make('linux', n, age=n)
        bad = self.make('linux', 41, age=2000)
        good = self.make('linux', 42, age=3000)
        real = self.helper.shutil.rmtree

        def fail_bad(path, *args, **kwargs):
            if str(path) == str(bad):
                raise OSError('device busy')
            return real(path, *args, **kwargs)

        with patch.object(self.helper.shutil, 'rmtree', side_effect=fail_bad):
            summary = self.prune(current)
        self.assertEqual(summary['retired'], [good.name])
        self.assertEqual(len(summary['errors']), 1)
        self.assertIn(bad.name, summary['errors'][0])
        self.assertTrue(bad.exists() and Path(str(bad) + '.owner.json').exists())
        # the record says what was started, so a later attempt or a warm launch finishes it
        self.assertEqual(json.loads(Path(str(bad) + '.owner.json').read_text())['state'], 'retiring')
        # the target goes before its record: a failure between them leaves only the terminal record
        again = self.make('linux', 43, age=4000)
        real_unlink = os.unlink

        def keep_records(path, *args, **kwargs):
            if str(path).endswith('.owner.json'):
                raise OSError('read-only')
            return real_unlink(path, *args, **kwargs)

        with patch.object(self.helper.os, 'unlink', side_effect=keep_records):
            summary = self.prune(current)
        self.assertEqual(summary['retired'], [])
        self.assertEqual(len(summary['errors']), 2)
        for path in (bad, again):
            self.assertFalse(path.exists())
            self.assertTrue(Path(str(path) + '.owner.json').exists())
            self.assertTrue(Path(str(path) + '.lock').exists())
        # a later prune removes the orphan records and lock files
        summary = self.prune(current)
        self.assertEqual(summary['errors'], [])
        for path in (bad, again):
            self.assertFalse(Path(str(path) + '.owner.json').exists())
            self.assertFalse(Path(str(path) + '.lock').exists())
        self.assertEqual(self.names(), sorted(p.name for p in [current] + [self.root / ('gate-build-linux-%s' % sha(n)) for n in (1, 2, 3)]))

    def test_a_later_prune_retries_a_retiring_target_and_it_keeps_no_slot(self):
        current = self.make('linux', 100, age=0)
        for n in range(1, 4):
            self.make('linux', n, age=n)
        half = self.make('linux', 41, age=2000)
        real = self.helper.shutil.rmtree

        def half_removed(path, *args, **kwargs):
            if str(path) == str(half):
                os.unlink(str(half / 'artifact'))  # the directory's own mtime is now the newest
                raise OSError('device busy')
            return real(path, *args, **kwargs)

        with patch.object(self.helper.shutil, 'rmtree', side_effect=half_removed):
            summary = self.prune(current)
        self.assertEqual(summary['retired'], [])
        self.assertEqual(len(summary['errors']), 1)
        record = Path(str(half) + '.owner.json')
        self.assertEqual(json.loads(record.read_text())['state'], 'retiring')
        self.assertEqual(self.helper.owner_state(str(half)), 'retiring')
        summary = self.prune(current)
        self.assertEqual(summary['retired'], [half.name])
        self.assertEqual(summary['errors'], [])
        self.assertNotIn(half.name, summary['kept'])
        self.assertFalse(half.exists() or record.exists() or Path(str(half) + '.lock').exists())
        self.assertEqual(len(self.names()), 4)

    def test_failed_removals_count_toward_the_limit_but_skips_do_not(self):
        current = self.make('linux', 100, age=0)
        for n in range(1, 4):
            self.make('linux', n, age=n)
        locked = self.make('linux', 30, age=9000)
        self.lock(locked)
        eligible = [self.make('linux', 40 + n, age=1000 + n) for n in range(12)]
        calls = []

        def busy(path, *args, **kwargs):
            calls.append(path)
            raise OSError('device busy')

        with patch.object(self.helper.shutil, 'rmtree', side_effect=busy):
            summary = self.prune(current)
        self.assertEqual(len(calls), 4)
        self.assertEqual(len(summary['errors']), 4)
        self.assertEqual(summary['retired'], [])
        self.assertEqual(summary['remaining'], 8)
        self.assertEqual([e['name'] for e in summary['skipped']], [locked.name])
        self.assertTrue(all(p.exists() for p in eligible))

    def test_orphan_records_and_locks_of_the_exact_job_are_collected(self):
        current = self.make('linux', 100, age=0)
        for n in range(1, 4):
            self.make('linux', n, age=n)

        def sidecars(job, n, *suffixes):
            base = str(self.root / ('gate-build-%s-%s' % (job, sha(n))))
            for suffix in suffixes:
                Path(base + suffix).write_text('{"schema": 1, "state": "completed"}')
            return [Path(base + suffix) for suffix in suffixes]

        both = sidecars('linux', 60, '.owner.json', '.lock')
        only_record = sidecars('linux', 61, '.owner.json')
        only_lock = sidecars('linux', 62, '.lock')
        held = sidecars('linux', 63, '.owner.json', '.lock')
        self.lock(self.root / ('gate-build-linux-%s' % sha(63)))
        mine = sidecars('linux', 100, '.owner.json')  # the current target's own sidecars are not orphans here
        other_job = sidecars('macos', 64, '.owner.json', '.lock') + sidecars('linux-2', 65, '.lock')
        stray = [self.root / 'gate-build-linux-notes.owner.json']
        stray[0].write_text('x')
        summary = self.prune(current)
        self.assertEqual(summary['errors'], [])
        for path in both + only_record + only_lock:
            self.assertFalse(path.exists(), path)
        for path in held + mine + other_job + stray:
            self.assertTrue(path.exists(), path)
        self.assertEqual([e['name'] for e in summary['skipped']], ['gate-build-linux-%s' % sha(63)])
        self.assertEqual(len(self.names()), 4)

    @unittest.skipIf(WINDOWS, 'symbolic links need a privilege on Windows')
    def test_an_orphan_record_that_is_a_link_is_left_alone(self):
        current = self.make('linux', 100, age=0)
        outside = self.tmp / 'valid.json'
        outside.write_text('{"schema": 1, "state": "completed"}')
        record = self.root / ('gate-build-linux-%s.owner.json' % sha(70))
        record.symlink_to(outside)
        summary = self.prune(current)
        self.assertTrue(os.path.islink(record))
        self.assertEqual(outside.read_text(), '{"schema": 1, "state": "completed"}')
        self.assertEqual(len(summary['skipped']), 1)

    def tmps(self):
        return sorted(p.name for p in self.root.iterdir() if p.name.endswith('.owner.json.tmp'))

    def test_a_failed_marking_write_strands_no_tmp_and_a_later_prune_retires(self):
        import errno
        current = self.make('linux', 100, age=0)
        for n in range(1, 4):
            self.make('linux', n, age=n)
        old = [self.make('linux', 40 + n, age=2000 + n) for n in range(4)]
        calls = []

        def full_disk(*args, **kwargs):
            calls.append(args)
            raise OSError(errno.ENOSPC, 'no space left on device')

        with patch.object(self.helper.os, 'replace', side_effect=full_disk):
            summary = self.prune(current)
        self.assertEqual(len(calls), 4)
        self.assertEqual(len(summary['errors']), 4)
        self.assertEqual(summary['retired'], [])
        self.assertEqual(self.tmps(), [])
        for path in old:
            self.assertEqual(json.loads(Path(str(path) + '.owner.json').read_text())['state'], 'completed')
        # the fault is cleared: nothing is wedged, the oldest go
        summary = self.prune(current)
        self.assertEqual(summary['errors'], [])
        self.assertEqual(len(summary['retired']), 4)
        self.assertEqual(self.tmps(), [])
        self.assertEqual(len(self.names()), 4)

    def test_a_failed_write_to_the_tmp_removes_it_too(self):
        import errno
        path = self.tmp / 'record.json'
        real = self.helper.os.fdopen

        def failing(fd, *args, **kwargs):
            f = real(fd, *args, **kwargs)
            f.write = lambda text: (_ for _ in ()).throw(OSError(errno.EIO, 'input/output error'))
            return f

        with patch.object(self.helper.os, 'fdopen', side_effect=failing):
            with self.assertRaises(OSError):
                self.helper.write_owner(str(path), {'schema': 1}, create=False)
        self.assertEqual(sorted(p.name for p in self.tmp.iterdir() if p.name.startswith('record')), [])
        with patch.object(self.helper.os, 'fdopen', side_effect=OSError(errno.EMFILE, 'too many open files')):
            with self.assertRaises(OSError):
                self.helper.write_owner(str(path), {'schema': 1}, create=False)
        self.assertEqual(sorted(p.name for p in self.tmp.iterdir() if p.name.startswith('record')), [])

    def test_write_owner_never_removes_a_tmp_it_did_not_create(self):
        path = self.tmp / 'record.json'
        stale = Path(str(path) + '.tmp')
        stale.write_text('someone else')
        with self.assertRaises(FileExistsError):
            self.helper.write_owner(str(path), {'schema': 1}, create=False)
        self.assertEqual(stale.read_text(), 'someone else')

    def test_a_stale_plain_tmp_is_cleared_and_the_target_retired(self):
        current = self.make('linux', 100, age=0)
        for n in range(1, 4):
            self.make('linux', n, age=n)
        old = self.make('linux', 40, age=2000)
        stale = Path(str(old) + '.owner.json.tmp')
        stale.write_text('{"schema": 1, "sta')  # a kill in the middle of the write
        summary = self.prune(current)
        self.assertEqual(summary['errors'], [])
        self.assertEqual(summary['retired'], [old.name])
        self.assertFalse(old.exists() or stale.exists() or Path(str(old) + '.owner.json').exists())

    @unittest.skipIf(WINDOWS, 'symbolic links need a privilege on Windows')
    def test_a_linked_tmp_skips_the_target_and_touches_nothing(self):
        current = self.make('linux', 100, age=0)
        for n in range(1, 4):
            self.make('linux', n, age=n)
        old = self.make('linux', 40, age=2000)
        outside = self.tmp / 'outside.json'
        outside.write_text('referent')
        link = Path(str(old) + '.owner.json.tmp')
        link.symlink_to(outside)
        summary = self.prune(current)
        self.assertEqual(summary['errors'], [])
        self.assertEqual(summary['retired'], [])
        self.assertEqual([e['name'] for e in summary['skipped']], [old.name])
        self.assertIn('temporary ownership record', summary['skipped'][0]['reason'])
        self.assertTrue(os.path.islink(link))
        self.assertEqual(outside.read_text(), 'referent')
        self.assertEqual((old / 'artifact').read_text(), 'built')
        self.assertEqual(json.loads(Path(str(old) + '.owner.json').read_text())['state'], 'completed')

    def test_an_orphan_tmp_is_swept(self):
        current = self.make('linux', 100, age=0)
        for n in range(1, 4):
            self.make('linux', n, age=n)
        base = str(self.root / ('gate-build-linux-%s' % sha(60)))
        orphan = Path(base + '.owner.json.tmp')
        orphan.write_text('{"schema": 1')
        other_job = self.root / ('gate-build-macos-%s.owner.json.tmp' % sha(61))
        other_job.write_text('x')
        mine = Path(str(current) + '.owner.json.tmp')
        mine.write_text('x')
        summary = self.prune(current)
        self.assertEqual(summary['errors'], [])
        self.assertFalse(orphan.exists())
        self.assertFalse(Path(base + '.lock').exists())
        self.assertTrue(other_job.exists() and mine.exists())

    @unittest.skipIf(WINDOWS, 'symbolic links need a privilege on Windows')
    def test_an_orphan_tmp_that_is_a_link_is_left_alone(self):
        current = self.make('linux', 100, age=0)
        outside = self.tmp / 'valid.json'
        outside.write_text('referent')
        base = str(self.root / ('gate-build-linux-%s' % sha(70)))
        link = Path(base + '.owner.json.tmp')
        link.symlink_to(outside)
        record = Path(base + '.owner.json')
        record.write_text('{"schema": 1, "state": "completed"}')
        summary = self.prune(current)
        self.assertTrue(os.path.islink(link))
        self.assertEqual(outside.read_text(), 'referent')
        self.assertTrue(record.exists())  # nothing is unlinked when any of the pair is refused
        self.assertEqual(len(summary['skipped']), 1)

    def test_clear_leftovers_removes_a_plain_tmp_and_refuses_a_linked_one(self):
        target = self.make('linux', 5, age=1, state='retiring')
        record = Path(str(target) + '.owner.json')
        tmp = Path(str(record) + '.tmp')
        tmp.write_text('half')
        self.helper.clear_leftovers(str(target), str(record))
        self.assertFalse(target.exists() or record.exists() or tmp.exists())
        gone = self.root / ('gate-build-linux-%s' % sha(6))
        record = Path(str(gone) + '.owner.json')
        record.write_text('{"schema": 1, "state": "completed"}')
        tmp = Path(str(record) + '.tmp')
        tmp.write_text('half')
        self.helper.clear_leftovers(str(gone), str(record))
        self.assertFalse(record.exists() or tmp.exists())
        if not WINDOWS:
            target = self.make('linux', 7, age=1, state='retiring')
            record = Path(str(target) + '.owner.json')
            outside = self.tmp / 'outside.json'
            outside.write_text('referent')
            tmp = Path(str(record) + '.tmp')
            tmp.symlink_to(outside)
            with self.assertRaises(self.helper.Refusal):
                self.helper.clear_leftovers(str(target), str(record))
            self.assertTrue(target.exists() and record.exists() and os.path.islink(tmp))
            self.assertEqual(outside.read_text(), 'referent')

    @unittest.skipIf(WINDOWS, 'POSIX errno of flock')
    def test_only_contention_means_the_lock_is_held(self):
        import errno
        path = str(self.tmp / 'x.lock')
        for number in (errno.EWOULDBLOCK, errno.EAGAIN, errno.EACCES, errno.EDEADLK):
            with patch('fcntl.flock', side_effect=OSError(number, 'busy')):
                self.assertIsNone(self.helper.try_lock(path))
        with patch('fcntl.flock', side_effect=OSError(errno.ENOLCK, 'no locks')):
            with self.assertRaises(self.helper.Refusal) as caught:
                self.helper.try_lock(path)
        self.assertIn('failed', str(caught.exception))
        self.assertIn(path, str(caught.exception))
        fd = self.helper.try_lock(path)
        self.assertIsNotNone(fd)
        self.assertIsNone(self.helper.try_lock(path))
        self.helper.unlock_and_close(fd)
        again = self.helper.try_lock(path)
        self.assertIsNotNone(again)
        self.helper.unlock_and_close(again)

    @unittest.skipIf(WINDOWS, 'POSIX modes')
    def test_group_writable_roots_still_prune(self):
        current = self.make('linux', 100, age=0)
        for n in range(1, 4):
            self.make('linux', n, age=n)
        old = self.make('linux', 40, age=2000)
        for path in (self.root, old, current):
            path.chmod(0o775)
        summary = self.prune(current)
        self.assertEqual(summary['retired'], [old.name])
        self.assertEqual(summary['errors'], [])

    def test_a_current_target_that_is_not_a_job_target_prunes_nothing(self):
        other = self.make('linux', 1, age=5000)
        for n in range(2, 8):
            self.make('linux', n, age=n)
        summary = self.prune(self.root / 'warm-target')
        self.assertEqual(summary['retired'], [])
        self.assertTrue(summary['errors'])
        self.assertTrue(other.exists())


class PruneLaunch(unittest.TestCase):
    """The launch holds the target lock and reports the prune without changing the gate's verdict."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix='gate-prune-launch-'))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.helper = load_helper()
        self.stand = StandIn(self.tmp / 'stand')
        self.root = self.tmp / 'cargo-home'
        self.root.mkdir()
        self.target = self.root / ('gate-build-linux-%s' % sha(100))
        self.receipt = self.tmp / 'receipt.json'
        self.job = dict(GITHUB_REPOSITORY='owner/repo', GITHUB_WORKSPACE=str(self.stand.work),
                        GITHUB_JOB='linux', GITHUB_RUN_ID='1', GITHUB_RUN_ATTEMPT='1')

    def old_targets(self, count=6):
        made = []
        for n in range(1, count + 1):
            path = self.root / ('gate-build-linux-%s' % sha(n))
            path.mkdir()
            (path / 'artifact').write_text('x')
            record = Path(str(path) + '.owner.json')
            record.write_text(json.dumps({'schema': 1, 'state': 'completed', 'status': 0}))
            when = time.time_ns() - (n * 100) * 10 ** 9
            for item in (path, record):
                os.utime(item, ns=(when, when))
            made.append(path)
        return made

    def args(self, *extra, warm=True, prune=True):
        flags = (['--prune-warm-targets'] if prune else []) + (['--warm-job-target'] if warm else [])
        return ['--target-dir', str(self.target), '--receipt', str(self.receipt)] + flags + list(extra) + [
            'cargo', 'qa', '--tier', 'release']

    def launch(self, args, **env):
        return run_helper(self.stand.work, args, self.stand.env(**dict(self.job, **env)))

    def test_prunes_before_the_gate_and_reports_it_in_the_receipt(self):
        old = self.old_targets()
        out = self.launch(self.args())
        self.assertEqual(out.returncode, 0, out.stdout + out.stderr)
        row = launches(self.receipt)[-1]
        self.assertEqual(sorted(row['prune']['retired']), sorted(p.name for p in old[3:]))
        self.assertEqual(row['prune']['errors'], [])
        self.assertEqual([p.exists() for p in old], [True] * 3 + [False] * 3)
        self.assertTrue(self.target.exists())

    def test_the_gate_verdict_is_the_gates_own_whatever_the_prune_does(self):
        self.old_targets()
        failed = self.launch(self.args(), FAKE_STATUS='3')
        self.assertEqual(failed.returncode, 3, failed.stdout + failed.stderr)
        self.assertIn('prune', launches(self.receipt)[-1])
        # a prune that cannot run still lets the gate run and keeps its status
        for status in ('0', '3'):
            args = self.helper.parse(self.args())
            args.target_dir = str(self.root / ('gate-build-linux-%s' % sha(200 + int(status))))
            with patch.object(self.helper, 'prune_warm_targets', side_effect=RuntimeError('boom')):
                got = self.helper.launch(args, env=self.stand.env(FAKE_STATUS=status, **self.job),
                                         cwd=str(self.stand.work))
            self.assertEqual(got, int(status))
            self.assertIn('boom', launches(self.receipt)[-1]['prune']['error'])

    def test_the_prune_flag_is_opt_in_and_needs_the_warm_flag(self):
        old = self.old_targets()
        out = self.launch(self.args(prune=False))
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertTrue(all(p.exists() for p in old))
        self.assertNotIn('prune', launches(self.receipt)[-1])
        cold = self.launch(self.args(warm=False))
        self.assertEqual(cold.returncode, self.helper.REFUSED, cold.stderr)
        self.assertIn('--prune-warm-targets', cold.stderr)
        self.assertTrue(all(p.exists() for p in old))

    def test_a_held_target_lock_refuses_and_the_lock_is_held_while_the_gate_runs(self):
        fd = self.helper.try_lock(str(self.target) + '.lock')
        out = self.launch(self.args())
        os.close(fd)
        self.assertEqual(out.returncode, self.helper.REFUSED, out.stdout + out.stderr)
        self.assertIn('held by another process', out.stderr)
        self.assertEqual(self.stand.launched(), [])
        seen = []

        def gate(command, **kwargs):
            probe = self.helper.try_lock(str(self.target) + '.lock')
            seen.append(probe)
            if probe is not None:
                os.close(probe)
            return 0

        args = self.helper.parse(self.args())
        with patch.object(self.helper.subprocess, 'call', side_effect=gate):
            self.helper.launch(args, env=self.stand.env(**self.job), cwd=str(self.stand.work))
        self.assertEqual(seen, [None])
        again = self.helper.try_lock(str(self.target) + '.lock')
        self.assertIsNotNone(again)
        os.close(again)

    def partly_retired(self, keep_a_subdirectory):
        """A warm-ready target whose retirement failed partway: its record says `retiring`, and either nothing
        or a subdirectory is left beside it."""
        first = self.launch(self.args())
        self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
        record = Path(str(self.target) + '.owner.json')
        doc = json.loads(record.read_text())
        doc.update(state='completed', status=0, warm_ready=True)
        record.write_text(json.dumps(doc))
        (self.target / 'deps').mkdir()
        (self.target / 'deps' / 'libx.rlib').write_text('built')
        (self.target / 'top-artifact').write_text('built')
        real = shutil.rmtree

        def fails_partway(path, *args, **kwargs):
            if str(path) != str(self.target):
                return real(path, *args, **kwargs)
            for name in os.listdir(path):
                if not (keep_a_subdirectory and name == 'deps'):
                    full = os.path.join(path, name)
                    real(full) if os.path.isdir(full) else os.unlink(full)
            if keep_a_subdirectory:
                os.unlink(os.path.join(path, 'deps', 'libx.rlib'))
                os.mkdir(os.path.join(path, 'deps', 'left-over'))
            raise OSError('device busy')

        with patch.object(self.helper.shutil, 'rmtree', side_effect=fails_partway):
            with self.assertRaises(OSError):
                self.helper.retire_target(str(self.target))
        self.assertEqual(json.loads(record.read_text())['state'], 'retiring')
        self.assertTrue(self.target.is_dir())
        self.assertEqual(os.listdir(self.target), ['deps'] if keep_a_subdirectory else [])
        return record

    def test_rerun_after_a_retirement_that_left_an_empty_directory_builds_clean(self):
        record = self.partly_retired(keep_a_subdirectory=False)
        again = self.launch(self.args(), GITHUB_RUN_ID='2')
        self.assertEqual(again.returncode, 0, again.stdout + again.stderr)
        self.assertEqual(launches(self.receipt)[-1]['mode'], 'warm-cold')
        self.assertEqual(json.loads(record.read_text())['state'], 'completed')
        self.assertEqual(len(self.stand.launched()), 2)

    def test_rerun_after_a_retirement_that_left_a_partial_directory_builds_clean(self):
        record = self.partly_retired(keep_a_subdirectory=True)
        again = self.launch(self.args(), GITHUB_RUN_ID='2')
        self.assertEqual(again.returncode, 0, again.stdout + again.stderr)
        self.assertEqual(launches(self.receipt)[-1]['mode'], 'warm-cold')
        self.assertFalse((self.target / 'deps').exists())
        self.assertEqual(json.loads(record.read_text())['state'], 'completed')

    @unittest.skipIf(WINDOWS, 'symbolic links need a privilege on Windows')
    def test_a_retiring_record_beside_a_linked_target_refuses_and_touches_nothing(self):
        record = self.partly_retired(keep_a_subdirectory=False)
        outside = self.tmp / 'outside'
        outside.mkdir()
        (outside / 'precious').write_text('x')
        self.target.rmdir()
        self.target.symlink_to(outside, target_is_directory=True)
        again = self.launch(self.args(), GITHUB_RUN_ID='2')
        self.assertEqual(again.returncode, self.helper.REFUSED, again.stdout + again.stderr)
        self.assertEqual((outside / 'precious').read_text(), 'x')
        self.assertTrue(os.path.islink(self.target))
        self.assertEqual(json.loads(record.read_text())['state'], 'retiring')

    @unittest.skipIf(WINDOWS, 'symbolic links need a privilege on Windows')
    def test_a_linked_root_in_a_real_launch_retires_nothing(self):
        old = self.old_targets()
        link = self.tmp / 'linked-home'
        link.symlink_to(self.root, target_is_directory=True)
        args = ['--target-dir', str(link / self.target.name), '--receipt', str(self.receipt),
                '--prune-warm-targets', '--warm-job-target', 'cargo', 'qa', '--tier', 'release']
        out = self.launch(args)
        self.assertEqual(out.returncode, 0, out.stdout + out.stderr)
        row = launches(self.receipt)[-1]
        self.assertEqual(row['prune']['retired'], [])
        self.assertTrue(any('is a link' in e for e in row['prune']['errors']), row['prune'])
        self.assertTrue(all((p / 'artifact').exists() and Path(str(p) + '.owner.json').exists() for p in old))
        self.assertTrue(self.target.exists())

    def test_the_prune_runs_before_the_claim_so_a_full_disk_recovers(self):
        old = self.old_targets()
        seen = []

        def disk_full(path):
            seen.append([p.exists() for p in old])
            raise OSError(28, 'No space left on device')

        args = self.helper.parse(self.args())
        with patch.object(self.helper, 'claim', side_effect=disk_full):
            status = self.helper.launch(args, env=self.stand.env(**self.job), cwd=str(self.stand.work))
        self.assertEqual(status, self.helper.REFUSED)
        self.assertEqual(seen, [[True] * 3 + [False] * 3])
        row = launches(self.receipt)[-1]
        self.assertEqual(sorted(row['prune']['retired']), sorted(p.name for p in old[3:]))
        self.assertIn('No space left', row['refusal'])
        self.assertEqual(self.stand.launched(), [])

    def test_a_refusal_before_the_claim_prunes_nothing(self):
        old = self.old_targets()
        out = self.launch(self.args(), RUSTC_WRAPPER='sccache')
        self.assertEqual(out.returncode, self.helper.REFUSED, out.stderr)
        self.assertTrue(all(p.exists() for p in old))
        self.assertNotIn('prune', launches(self.receipt)[-1])

    def test_rerun_after_a_partial_retirement_does_not_refuse(self):
        first = self.launch(self.args())
        self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
        record = Path(str(self.target) + '.owner.json')
        self.assertTrue(record.exists())
        shutil.rmtree(self.target)  # the target went, the terminal record stayed
        second = self.launch(self.args(), GITHUB_RUN_ID='2')
        self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
        shutil.rmtree(self.target)
        record.unlink()
        self.target.mkdir()  # an empty directory is all that is left
        third = self.launch(self.args(), GITHUB_RUN_ID='3')
        self.assertEqual(third.returncode, 0, third.stdout + third.stderr)
        self.assertEqual([row['mode'] for row in launches(self.receipt)][-2:], ['warm-cold'] * 2)

    def test_the_retry_does_not_prune(self):
        old = self.old_targets()
        first = self.launch(self.args(), FAKE_STATUS='1', FAKE_FAILED='rdy-qa/test/io')
        self.assertEqual(first.returncode, 1, first.stderr)
        self.assertEqual(sum(not p.exists() for p in old), 3)
        retry = self.launch(['--target-dir', str(self.target), '--receipt', str(self.receipt),
                             '--retry-job-target', 'cargo', 'qa', '--tier', 'release',
                             '--retry-failed', 'target/qa/report.json'])
        self.assertEqual(retry.returncode, 0, retry.stdout + retry.stderr)
        self.assertNotIn('prune', launches(self.receipt)[-1])


def step_named(job, name):
    [step] = [s for s in job['steps'] if s.get('name') == name]
    return step


if __name__ == '__main__':
    unittest.main()
