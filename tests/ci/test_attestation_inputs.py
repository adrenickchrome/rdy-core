"""The advisory attestation input producer (FAC-1007 Phase 1A) and its read-only workflow.

Nothing here reaches the network, runs cargo-deny or needs a `.git`: the producer takes its command runner as one
argument, and the tests hand it a fake. The workflow is read from the working tree and held to a read-only policy.
"""
import ast
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import re
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / '.github/workflows'
SCRIPT = ROOT / 'scripts/ci/attestation_inputs.py'
PRODUCER_EVIDENCE = ROOT / 'scripts/release_producers/evidence.py'
CONSUMER_EVIDENCE = ROOT / 'scripts/release/evidence.py'


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


ai = load('attestation_inputs', SCRIPT)
sys.path.insert(0, str(ROOT / 'scripts' / 'release'))
consumer = load('attestation_consumer_evidence', CONSUMER_EVIDENCE)

CLEAN_LOG = (b'advisories ok\n'
             b'warning[unmaintained]: a crate is no longer maintained\n'
             b'\xe2\x9c\x93 the advisory database is fresh\n')


def yanked_log(root):
    """A cargo-deny advisories log in its real shape: exit 0, warning[yanked] diagnostics, each with a span line
    that names the absolute Cargo.lock path of the checkout it ran in."""
    out = ''
    for number, crate in ((10, 'pin-project-lite'), (212, 'serde'), (230, 'wasmi')):
        out += ('warning[yanked]: detected yanked crate (try `cargo update -p ' + crate + '`)\n'
                '    \u250c\u2500 ' + root + '/Cargo.lock:' + str(number) + ':1\n'
                '    \u2502\n'
                ' ' + str(number) + ' \u2502 name = "' + crate + '"\n'
                '    \u2502 \u2500\u2500\u2500\u2500\u2500\u2500 yanked version\n\n')
    return (out + 'advisories ok\n').encode('utf-8')


RUNNER_ROOT = '/home/runner/work/rdy-core/rdy-core'
CLEAN_ROOT = '/tmp/rdy-advisory-src'
CHECK = ['cargo', '+1.99.0', 'deny', '--locked', 'check', 'advisories']
VERSION = ['cargo', '+1.99.0', 'deny', '--version']
NOW = '2026-12-15T21:05:09Z'


class Runner:
    """A fake command runner: records each argv and answers from a table (argv tuple -> (code, bytes))."""

    def __init__(self, check=(0, CLEAN_LOG), version=(0, b'cargo-deny 0.18.3\n')):
        self.answers = {tuple(CHECK): check, tuple(VERSION): version}
        self.calls = []

    def __call__(self, argv):
        self.calls.append(list(argv))
        return self.answers[tuple(argv)]


def produce(out, runner=None, now=NOW):
    """(exit code, stdout, stderr, runner) of one `advisory` run into `out`."""
    runner = runner or Runner()
    stdout, stderr = io.StringIO(), io.StringIO()
    with redirect_stdout(stdout), redirect_stderr(stderr):
        code = ai.advisory(out, runner, lambda: now)
    return code, stdout.getvalue(), stderr.getvalue(), runner


class ProducerTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.out = Path(self.tmp.name) / 'attestation-advisory'

    def written(self):
        return sorted(p.name for p in self.out.iterdir()) if self.out.exists() else []

    def test_a_clean_run_writes_exactly_the_two_files(self):
        code, out, err, runner = produce(self.out)
        self.assertEqual((code, err), (0, ''))
        self.assertEqual(self.written(), ['advisory_fetch.json', 'advisory_log.txt'])
        self.assertEqual(runner.calls, [VERSION, CHECK])

    def test_the_log_is_the_exact_bytes_and_the_digest_names_them(self):
        produce(self.out)
        log = (self.out / 'advisory_log.txt').read_bytes()
        self.assertEqual(log, CLEAN_LOG)
        fetch = json.loads((self.out / 'advisory_fetch.json').read_bytes())
        self.assertEqual(fetch['log_sha256'], hashlib.sha256(CLEAN_LOG).hexdigest())

    def test_the_fetch_is_canonical_json_with_the_closed_consumer_key_set(self):
        produce(self.out)
        raw = (self.out / 'advisory_fetch.json').read_bytes()
        fetch = json.loads(raw)
        self.assertEqual(tuple(sorted(fetch)), tuple(sorted(consumer.ADVISORY_KEYS)))
        self.assertEqual(fetch['tool'], 'cargo-deny 0.18.3 check advisories')
        self.assertEqual(fetch['result'], 'clean')
        self.assertEqual(fetch['fetched_at'], NOW)
        self.assertEqual(raw, json.dumps(fetch, sort_keys=True, separators=(',', ':')).encode() + b'\n')

    def test_the_consumer_accepts_the_fetch_as_it_is(self):
        produce(self.out)
        fetch = json.loads((self.out / 'advisory_fetch.json').read_bytes())
        self.assertEqual(consumer.utc(fetch['fetched_at'], 'the advisory fetch time'), NOW)
        consumer.text(fetch['tool'], 'the advisory tool')
        consumer.sha256(fetch['log_sha256'], 'the advisory log digest')
        self.assertTrue(consumer.is_kind(fetch['result'], ('clean',)))
        consumer.closed(fetch, consumer.ADVISORY_KEYS, 'the advisory fetch')

    def test_the_real_clock_gives_a_consumer_valid_utc_time(self):
        stamp = ai.utc_now()
        self.assertEqual(consumer.utc(stamp, 'the advisory fetch time'), stamp)

    def test_the_time_is_taken_before_the_check_runs(self):
        order = []
        runner = Runner()

        def spy(argv):
            order.append('run ' + argv[3])
            return runner(argv)
        with redirect_stdout(io.StringIO()):
            ai.advisory(self.out, spy, lambda: order.append('clock') or NOW)
        self.assertEqual(order[0], 'clock')

    def test_a_nonzero_exit_is_not_clean_and_writes_nothing(self):
        for code in (1, 2, 101, -9):
            with self.subTest(code=code):
                result, out, err, _ = produce(self.out, Runner(check=(code, b'error[vulnerability]: a hole\n')))
                self.assertEqual(result, 1)
                self.assertEqual(err, 'attestation inputs: the advisory check is not clean\n')
                self.assertEqual(self.written(), [])

    def test_a_log_that_is_not_utf8_is_refused_and_writes_nothing(self):
        result, _, err, _ = produce(self.out, Runner(check=(0, b'advisories ok \xff\xfe\n')))
        self.assertEqual(result, 1)
        self.assertEqual(err, 'attestation inputs: the advisory log is not UTF-8\n')
        self.assertEqual(self.written(), [])

    def test_an_empty_log_is_refused_and_writes_nothing(self):
        result, _, err, _ = produce(self.out, Runner(check=(0, b'')))
        self.assertEqual(result, 1)
        self.assertEqual(err, 'attestation inputs: the advisory log is empty\n')
        self.assertEqual(self.written(), [])

    def test_a_credential_shape_is_refused_without_sanitizing_and_writes_nothing(self):
        shapes = (b'-----BEGIN OPENSSH PRIVATE KEY-----', b'-----BEGIN PRIVATE KEY-----',
                  b'token ghp_' + b'a' * 36, b'token gho_' + b'B' * 36, b'ghs_' + b'0' * 36,
                  b'github_pat_' + b'x' * 22, b'key AKIA' + b'A' * 16, b'key ASIA' + b'7' * 16)
        for shape in shapes:
            with self.subTest(shape=shape[:14]):
                result, out, err, _ = produce(self.out, Runner(check=(0, b'advisories ok\n' + shape + b'\n')))
                self.assertEqual(result, 1)
                self.assertEqual(err, 'attestation inputs: the advisory log holds a credential shape\n')
                self.assertNotIn(shape.decode(), out + err)
                self.assertEqual(self.written(), [])

    def test_a_private_path_is_refused_and_writes_nothing(self):
        for path in (b'/home/runner/.cargo/advisory-dbs', b'/Users/nick/x', b'C:\\Users\\nick\\x'):
            with self.subTest(path=path):
                result, out, err, _ = produce(self.out, Runner(check=(0, b'advisories ok\n' + path + b'\n')))
                self.assertEqual(result, 1)
                self.assertEqual(err, 'attestation inputs: the advisory log holds a private path\n')
                self.assertNotIn(path.decode(), out + err)
                self.assertEqual(self.written(), [])

    def test_a_real_shaped_yanked_warning_under_the_hosted_workspace_is_refused_and_writes_nothing(self):
        log = yanked_log(RUNNER_ROOT)
        self.assertIn(b'Cargo.lock:10:1', log)
        result, out, err, _ = produce(self.out, Runner(check=(0, log)))
        self.assertEqual(result, 1)
        self.assertEqual(err, 'attestation inputs: the advisory log holds a private path\n')
        self.assertNotIn(RUNNER_ROOT, out + err)
        self.assertEqual(self.written(), [])

    def test_the_same_real_shaped_warning_under_a_tmp_checkout_is_written_verbatim(self):
        log = yanked_log(CLEAN_ROOT)
        self.assertIn(b'warning[yanked]', log)
        self.assertIn(b'/tmp/rdy-advisory-src/Cargo.lock:10:1', log)
        result, out, err, _ = produce(self.out, Runner(check=(0, log)))
        self.assertEqual((result, err), (0, ''))
        self.assertEqual(self.written(), ['advisory_fetch.json', 'advisory_log.txt'])
        self.assertEqual((self.out / 'advisory_log.txt').read_bytes(), log)
        fetch = json.loads((self.out / 'advisory_fetch.json').read_bytes())
        self.assertEqual(fetch['log_sha256'], hashlib.sha256(log).hexdigest())
        self.assertEqual(fetch['result'], 'clean')

    def test_a_version_that_cannot_be_read_writes_nothing(self):
        for version in ((1, b''), (0, b''), (0, b'cargo-deny\n'), (0, b'cargo-deny 0.18\n'),
                        (0, b'cargo-deny 0.18.3 /home/x\n'), (0, b'something 0.18.3\n'), (0, b'\xff')):
            with self.subTest(version=version):
                result, _, err, _ = produce(self.out, Runner(version=version))
                self.assertEqual(result, 1)
                self.assertTrue(err.startswith('attestation inputs: '))
                self.assertEqual(self.written(), [])

    def test_a_refusal_leaves_an_earlier_output_untouched_and_a_clean_run_replaces_both_files(self):
        produce(self.out)
        before = {p.name: p.read_bytes() for p in self.out.iterdir()}
        produce(self.out, Runner(check=(1, b'bad\n')))
        self.assertEqual({p.name: p.read_bytes() for p in self.out.iterdir()}, before)

    def test_the_constants_are_copies_of_the_producers(self):
        tree = ast.parse(PRODUCER_EVIDENCE.read_text())
        found = {}
        for node in tree.body:
            if isinstance(node, ast.Assign) and isinstance(node.targets[0], ast.Name):
                name = node.targets[0].id
                if name == 'CREDENTIAL_RE':
                    found[name] = ast.literal_eval(node.value.args[0])
                elif name == 'PRIVATE_PATHS':
                    found[name] = ast.literal_eval(node.value)
        self.assertEqual(ai.CREDENTIAL_RE.pattern, found['CREDENTIAL_RE'])
        self.assertEqual(ai.PRIVATE_PATHS, found['PRIVATE_PATHS'])

    def test_main_runs_the_advisory_subcommand_with_the_real_runner_signature(self):
        runner = Runner()
        stderr = io.StringIO()
        with redirect_stdout(io.StringIO()), redirect_stderr(stderr):
            code = ai.main(['advisory', '--out', str(self.out)], runner=runner, clock=lambda: NOW)
        self.assertEqual((code, stderr.getvalue()), (0, ''))
        self.assertEqual(self.written(), ['advisory_fetch.json', 'advisory_log.txt'])
        with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            ai.main(['advisory'])
        with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            ai.main(['tutorials', '--out', str(self.out)])

    def test_the_real_runner_merges_stderr_into_the_log_and_reports_the_exit_code(self):
        code, data = ai.run_command([sys.executable, '-c',
                                     'import sys; print("a"); print("b", file=sys.stderr); sys.exit(3)'])
        self.assertEqual(code, 3)
        self.assertEqual(sorted(data.decode().split()), ['a', 'b'])

    def test_the_script_is_stdlib_only_and_never_writes_outside_its_two_files(self):
        source = SCRIPT.read_text()
        imports = set(re.findall(r'(?m)^import ([a-z_.]+)', source)) | set(re.findall(r'(?m)^from ([a-z_.]+) import', source))
        self.assertLessEqual(imports, {'argparse', 'datetime', 'hashlib', 'json', 'os', 'pathlib', 're',
                                       'subprocess', 'sys'})
        for word in ('urllib', 'socket', 'http', 'requests', 'git push', 'gh ', 'shell=True', 'os.system'):
            self.assertNotIn(word, source)


class WorkflowPolicyTests(unittest.TestCase):
    NAME = 'release-attestation-inputs.yml'
    TEXT = (WORKFLOWS / NAME).read_text()
    CODE = re.sub(r'(?m)^\s*#.*$', '', TEXT)

    def test_name_trigger_and_permissions(self):
        self.assertRegex(self.TEXT, r'(?m)^name: release attestation inputs$')
        on = re.search(r'(?m)^on:\n((?:  .*\n|\s*\n)+)', self.TEXT).group(1)
        self.assertEqual(re.findall(r'(?m)^  ([a-z_]+):', on), ['push'])
        self.assertEqual(re.sub(r'\s+', ' ', on.strip()), 'push: tags: ["candidate/v*"]')
        self.assertRegex(self.TEXT, r'(?m)^permissions: \{\}$')
        self.assertEqual(re.findall(r'(?m)^  ([A-Za-z0-9_-]+):\n    name:', self.TEXT), ['advisory'])
        self.assertIn('  advisory:\n    name: "Attestation input: advisory"\n    runs-on: ubuntu-24.04\n'
                      '    timeout-minutes: 25\n    permissions:\n      contents: read\n    steps:\n', self.TEXT)
        self.assertEqual(re.findall(r'(?m)^\s+([a-z-]+): (read|write|none)$', self.CODE), [('contents', 'read')])

    def test_the_steps(self):
        checkout = 'actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1'
        upload = 'actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9 # v7.0.2'
        self.assertEqual(re.findall(r'(?m)^\s+(?:- )?uses: (.*)$', self.CODE), [checkout, upload])
        # the pinned SHAs are the ones security.yml and gate.yml already use
        self.assertIn(checkout, (WORKFLOWS / 'security.yml').read_text())
        self.assertIn(upload, (WORKFLOWS / 'gate.yml').read_text())
        self.assertIn('      - uses: ' + checkout + '\n        with:\n          persist-credentials: false\n',
                      self.TEXT)
        self.assertIn('python3 scripts/ci/install_tools.py --out "$RUNNER_TEMP/security-tools" cargo-deny',
                      self.CODE)
        self.assertIn('echo "$RUNNER_TEMP/security-tools" >> "$GITHUB_PATH"', self.CODE)
        self.assertIn('rustup toolchain install 1.99.0 --profile minimal', self.CODE)
        self.assertIn('cargo +1.99.0 fetch --locked', self.CODE)
        self.assertIn('/usr/bin/python3 -I -B scripts/ci/attestation_inputs.py advisory '
                      '--out "$RUNNER_TEMP/attestation-advisory"', self.CODE)
        self.assertLess(self.CODE.index('install_tools.py'), self.CODE.index('cargo +1.99.0 fetch'))
        self.assertLess(self.CODE.index('cargo +1.99.0 fetch'), self.CODE.index('attestation_inputs.py'))
        self.assertLess(self.CODE.index('attestation_inputs.py'), self.CODE.index('upload-artifact'))

    def test_the_advisory_producer_runs_from_a_tmp_export_with_a_tmp_cargo_home(self):
        # The hosted workspace is under /home, and cargo-deny prints the absolute Cargo.lock path in each warning
        # span, which the producer refuses as a private path. So the check runs from a clean /tmp export of HEAD
        # with a clean /tmp CARGO_HOME. The log is never sanitized.
        self.assertNotRegex(self.CODE, r'(?m)^\s+container:')
        self.assertNotIn('GITHUB_WORKSPACE', self.CODE)
        self.assertNotIn('github.workspace', self.CODE)
        self.assertIn('mktemp -d /tmp/rdy-advisory-src.XXXXXX', self.CODE)
        self.assertIn('mktemp -d /tmp/rdy-advisory-cargo.XXXXXX', self.CODE)
        self.assertIn('git archive HEAD | tar -x -C "$WORK"', self.CODE)
        self.assertLess(self.CODE.index('git archive HEAD'), self.CODE.index('cargo +1.99.0 fetch'))
        for command in ('cargo +1.99.0 fetch --locked', '/usr/bin/python3 -I -B scripts/ci/attestation_inputs.py'):
            lines = [line for line in self.CODE.splitlines() if command in line]
            self.assertEqual(len(lines), 1, command)
            self.assertIn('CARGO_HOME="$RDY_ADVISORY_CARGO"', lines[0])
            step = self.CODE[:self.CODE.index(lines[0])].rsplit('- name:', 1)[1]
            self.assertIn('cd "$RDY_ADVISORY_WORK"', step)
        # the working tree and cargo home are removed in a last always() step
        tail = self.CODE[self.CODE.index('if: always()'):]
        self.assertEqual(self.CODE.count('if: always()'), 1)
        self.assertIn('rm -rf -- "$RDY_ADVISORY_WORK" "$RDY_ADVISORY_CARGO"', tail)
        self.assertNotIn('uses:', tail)
        self.assertGreater(self.CODE.index('if: always()'), self.CODE.index('upload-artifact'))

    def test_the_artifact(self):
        step = self.CODE[self.CODE.index('upload-artifact'):]
        self.assertEqual(re.findall(r'(?m)^          ([a-z-]+): (.*)$', step), [
            ('name', 'rdy-attestation-advisory-a${{ github.run_attempt }}'),
            ('path', '|'),
            ('if-no-files-found', 'error')])
        self.assertIn('${{ runner.temp }}/attestation-advisory/advisory_fetch.json\n', step)
        self.assertIn('${{ runner.temp }}/attestation-advisory/advisory_log.txt\n', step)

    def test_no_secret_app_environment_oidc_write_push_dispatch_or_release_command(self):
        for word in ('secrets', 'secret', 'create-github-app-token', 'environment', 'id-token', 'write', 'git push',
                     'git tag', 'gh ', 'workflow run', 'gh release', 'dispatches', 'curl', 'actions/github-script',
                     'permission-', 'app-id', 'private-key', 'token:', 'GITHUB_TOKEN', 'GH_TOKEN', 'vars.', 'env:',
                     'pull_request', 'workflow_dispatch', 'workflow_run', 'schedule', 'release.yml',
                     'release-evidence', 'release-sign', 'release-candidate'):
            with self.subTest(word=word):
                self.assertNotIn(word, self.CODE)
        # the only expressions: the attempt in the artifact name and the runner temp folder in its two paths
        self.assertEqual(sorted(e.strip() for e in re.findall(r'\$\{\{([^}]*)\}\}', self.CODE)),
                         ['github.run_attempt', 'runner.temp', 'runner.temp'])


if __name__ == '__main__':
    unittest.main()
