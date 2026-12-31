"""Candidate build and isolated rehearsal contracts, with no network, GitHub write, key or signature."""
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile

ROOT = Path(__file__).resolve().parents[2]


def toml_parser(import_module=importlib.import_module):
    """tomllib (Python 3.11 and later), else the test-only tomli of requirements-release-producers.txt (Python
    3.9 and 3.10), else None. The caller turns None into a failure, never a skip."""
    for name in ('tomllib', 'tomli'):
        try:
            return import_module(name)
        except ImportError:
            continue
    return None


tomllib = toml_parser()
TOML_MISSING = ('reading the manifest needs tomllib (Python 3.11 or later) or the test-only tomli: install it with '
                'python3 -m pip install --require-hashes -r tests/ci/requirements-release-producers.txt')


def load(name):
    spec = importlib.util.spec_from_file_location(name, ROOT / 'scripts/release' / (name + '.py'))
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module  # rehearse.py imports candidate.py: one module, one error class
    spec.loader.exec_module(module)
    return module


CANDIDATE = load('candidate')
sys.path.insert(0, str(Path(__file__).resolve().parent))
import test_release_guide as guide_tests  # noqa: E402
REHEARSE = load('rehearse')
ControllerError = CANDIDATE.ControllerError
WORKFLOW = (ROOT / '.github/workflows/release-candidate.yml').read_text()
BUILD_WORKFLOW = ROOT / '.github/workflows/release-build.yml'
# The sign job of release-candidate.yml as it was at the base of the publish change (50902361), by its text.
BASE_SIGN_JOB_SHA256 = '1e9fe2aee1b9ef7a2a9f7c25797690503b4effe6bbd4ba841c51d54675b785e2'

MAC = 'aarch64-apple-darwin'
LINUX = 'x86_64-unknown-linux-gnu'
WINDOWS = 'x86_64-pc-windows-msvc'
V = '0.42.0'
S = 'a' * 40
RUN_ID = 9001
ATTEMPT = 2
# the release-build.yml run whose artifacts the assembly takes, and the gate.yml run whose counts it records
BUILD_RUN_ID = 8001
GATE_RUN_ID = 7001

# The candidate's build (`candidate.py build`): rdy, then rdy-qa's two release tools without the `qa`
# feature, in the same target.
RELEASE_TOOLS = ['qa-release-package', 'qa-release-sources']
REDUCED_BUILD = [
    ['build', '--release', '--locked', '-p', 'rdy-cli', '--bin', 'rdy'],
    ['build', '--release', '--locked', '-p', 'rdy-qa', '--no-default-features', '--bin', 'qa-release-sources',
     '--bin', 'qa-release-package'],
]
# The rdy-qa modules that release_install and release_notices reach; every other module is `qa`.
REDUCED_MODULES = sorted(['daemon', 'edit_loop', 'fixtures', 'instructions', 'intake', 'mcp', 'platform',
                          'release_install', 'release_keys', 'release_notices', 'seams', 'soak', 'tensions'])
# rdy-qa's normal dependencies without `qa`: what those modules use.
REDUCED_NORMAL_DEPENDENCIES = sorted([
    'clap', 'postcard', 'rdy-daemon', 'rdy-engine', 'rdy-mcp', 'rdy-model', 'rdy-schema', 'rdy-store', 'regex',
    'serde', 'serde_json', 'serde_yaml_ng', 'sha2', 'spdx', 'ssh-key', 'tempfile', 'tokio', 'toml'])
# The direct dependencies that only `qa` modules use.
QA_ONLY_DEPENDENCIES = sorted(['ed25519-dalek', 'proptest', 'rcgen', 'rdy-render', 'rustls', 'zstd'])
# The `gate-graph` pins: optional, and only that feature turns them on.
GATE_GRAPH_PINS = sorted(['enum_dispatch', 'num-traits', 'spin', 'zerocopy'])


def sha(data):
    return hashlib.sha256(data).hexdigest()


def git(repo, *args):
    env = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1',
               GIT_AUTHOR_NAME='t', GIT_AUTHOR_EMAIL='t@example.invalid',
               GIT_COMMITTER_NAME='t', GIT_COMMITTER_EMAIL='t@example.invalid')
    out = subprocess.run(['git', '-C', str(repo)] + list(args), check=True, env=env,
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    return out.stdout.decode().strip()


def commit_version(repo, version, message):
    (repo / 'Cargo.toml').write_text(
        '[workspace]\nmembers = ["crates/*"]\n\n[workspace.package]\nedition = "2024"\n'
        'version = "' + version + '"\n')
    git(repo, 'add', 'Cargo.toml')
    git(repo, 'commit', '-q', '-m', message)
    return git(repo, 'rev-parse', 'HEAD')


def tar_gz(members):
    """A .tar.gz with (name, bytes or None for a directory, kind) members."""
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode='w:gz') as archive:
        for name, data, kind in members:
            info = tarfile.TarInfo(name)
            if kind == 'dir':
                info.type = tarfile.DIRTYPE
                info.mode = 0o755
                archive.addfile(info)
            elif kind == 'link':
                info.type = tarfile.SYMTYPE
                info.linkname = data
                archive.addfile(info)
            else:
                info.size = len(data)
                info.mode = 0o755
                archive.addfile(info, io.BytesIO(data))
    return buffer.getvalue()


def release_archive(target, binary=b'\x7fELF rdy release binary /rdy/crates/rdy-cli/src/main.rs\n', preview=True):
    """A packaged archive: the preview family (the retained signer tools' fixtures), or the plain one."""
    stem = 'rdy-' + V + ('-preview-' if preview else '-') + target
    exe = 'rdy.exe' if target == WINDOWS else 'rdy'
    members = [(stem, None, 'dir'), (stem + '/' + exe, binary, 'file'),
               (stem + '/LICENSE-MIT', b'MIT\n', 'file'),
               (stem + '/LICENSE-APACHE', b'Apache\n', 'file'),
               (stem + '/THIRD-PARTY-NOTICES.txt', b'notices\n', 'file')]
    if preview:
        members.append((stem + '/PREVIEW.txt', b'preview\n', 'file'))
    return tar_gz(members)


def gate_report_value():
    return {'revision': S[:9], 'dirty': False, 'pass': True, 'mode': 'skip-perf',
            'gates': [{'name': 'fmt', 'pass': True, 'detail': ''},
                      {'name': 'workspace tests', 'pass': True,
                       'detail': '120 passed, 0 failed, 3 ignored, 0 skipped'},
                      {'name': 'lib', 'pass': True, 'detail': '40 passed, 0 failed, 0 ignored, 0 skipped'}],
            'areas': [{'name': 'cli', 'passed': 30, 'failed': 0, 'ignored': 1, 'skipped': 0},
                      {'name': 'release', 'passed': 10, 'failed': 0, 'ignored': 0, 'skipped': 0}]}


def gate_report(**change):
    report = gate_report_value()
    report.update(change)
    return json.dumps(report).encode()


FAST_GATE = {'passed': 200, 'failed': 0, 'ignored': 4, 'prerequisite_skipped': 0}


def build_receipt(for_target, archive_bytes, **change):
    receipt = {'schema': 2, 'repository': 'adrenickchrome/rdy-core', 'version': V, 'commit': S,
               'target': for_target, 'run_id': BUILD_RUN_ID, 'run_attempt': ATTEMPT,
               'archive': {'name': CANDIDATE.archive_name(V, for_target), 'sha256': sha(archive_bytes),
                           'size': len(archive_bytes)},
               'host_paths': 0,
               'sources': [{'name': 'imbl-7.0.2.crate', 'sha256': 'b' * 64, 'size': 155700}]}
    receipt.update(change)
    return receipt


def build_jobs():
    """The text of each job of release-build.yml, by job id."""
    return workflow_jobs(BUILD_WORKFLOW.read_text())


def gate_counts(folder, targets, counts=None):
    """One fast-gate.json per target under `folder`, as the assembly job downloads them: target -> file."""
    files = {}
    for target in targets:
        path = Path(folder) / 'gate' / target / 'fast-gate.json'
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(plain_json(FAST_GATE if counts is None else counts[target]))
        files[target] = path
    return files


def checker_download(checker):
    """The install job's download of its checker: by the id the check job chose, out of the build run."""
    return ('          artifact-ids: ${{ needs.check.outputs.' + checker.replace('-', '_') + '_id }}\n'
            '          run-id: ${{ needs.check.outputs.build_run_id }}\n'
            '          github-token: ${{ github.token }}\n'
            '          path: ${{ runner.temp }}/checker\n'
            '          merge-multiple: true\n'
            '          digest-mismatch: error\n')


def release_runs(folder, targets):
    """The arguments of `assemble` that name the gate run and the build run."""
    return {'gate_run_id': GATE_RUN_ID, 'build_run_id': BUILD_RUN_ID, 'build_run_attempt': ATTEMPT,
            'fast_gates': gate_counts(folder, targets)}


def plain_json(value):
    """JSON bytes a hostile or careless writer might send: sorted, but floats allowed."""
    return (json.dumps(value, sort_keys=True, separators=(',', ':')) + '\n').encode()


def workflow_jobs(text):
    """The text of each job under the top-level `jobs:` key, by job id."""
    lines = text.splitlines(True)
    start = lines.index('jobs:\n') + 1
    jobs, name = {}, None
    for line in lines[start:]:
        if line[:1] not in (' ', '\n', '#'):
            break
        match = re.match(r'  ([A-Za-z0-9_-]+):\n$', line)
        if match:
            name = match.group(1)
            jobs[name] = ''
        elif name:
            jobs[name] += line
    return jobs


def artifact_zip(path, members):
    with zipfile.ZipFile(path, 'w') as z:
        for name, data in members:
            # a fixed member time: equal members give equal bytes, whenever they are written
            info = zipfile.ZipInfo(name, date_time=(2026, 11, 8, 0, 0, 0))
            info.compress_type = z.compression
            info.external_attr = 0o600 << 16
            z.writestr(info, data)
    data = path.read_bytes()
    return 'sha256:' + sha(data)


class Fixture(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.archives = {MAC: release_archive(MAC), LINUX: release_archive(LINUX)}

    def build_input(self, target, receipt=None, extra=(), name=None, artifact_id=None):
        folder = self.tmp / ('in-' + target + '-' + str(len(list(self.tmp.iterdir()))))
        folder.mkdir()
        archive = self.archives[target]
        receipt = build_receipt(target, archive) if receipt is None else receipt
        members = [(name or CANDIDATE.archive_name(V, target), archive),
                   ('build-' + target + '.json', plain_json(receipt))] + list(extra)
        digest = artifact_zip(folder / 'artifact.zip', members)
        return (folder, artifact_id or (100 if target == MAC else 200), digest)

    def assemble(self, inputs, out=None):
        out = out or self.tmp / 'candidate'
        return CANDIDATE.assemble(inputs, version=V, commit=S, run_id=RUN_ID, run_attempt=ATTEMPT,
                                  out=out, **release_runs(self.tmp, (MAC, LINUX))), out


class rsig4_Candidate(Fixture):
    def test_rsig4_candidate_ref_binds_source_and_version(self):
        repo = self.tmp / 'repo'
        repo.mkdir()
        git(repo, 'init', '-q', '-b', 'main')
        commit_version(repo, '0.41.0', 'base')
        good = commit_version(repo, V, 'release')
        git(repo, 'tag', 'candidate/v' + V, good)
        # a side commit reachable only through a merge's second parent
        git(repo, 'checkout', '-q', '-b', 'side')
        side = commit_version(repo, '0.43.0', 'side')
        git(repo, 'checkout', '-q', 'main')
        git(repo, 'merge', '-q', '--no-ff', '-m', 'merge side', 'side')
        git(repo, 'tag', 'candidate/v0.43.0', side)
        git(repo, 'tag', '-a', '-m', 'annotated', 'candidate/v0.44.0', good)
        git(repo, 'tag', 'candidate/v0.45.0', good)
        git(repo, 'tag', 'candidate/v0.0.0', good)

        facts = CANDIDATE.check_ref(repo, 'refs/tags/candidate/v' + V, good, 'refs/heads/main')
        self.assertEqual(facts, {'ref': 'refs/tags/candidate/v' + V, 'version': V, 'commit': good,
                                 'targets': [MAC, WINDOWS, LINUX]})

        def refused(ref, sha_, reason):
            with self.assertRaises(ControllerError) as caught:
                CANDIDATE.check_ref(repo, ref, sha_, 'refs/heads/main')
            self.assertEqual(str(caught.exception), reason)

        refused('refs/heads/main', good, 'the ref is not refs/tags/candidate/v<V>')
        refused('refs/tags/v' + V, good, 'the ref is not refs/tags/candidate/v<V>')
        refused('refs/tags/candidate/v0.42.1', good, 'the ref is not refs/tags/candidate/v<V>')
        refused('refs/tags/candidate/v1.42.0', good, 'the ref is not refs/tags/candidate/v<V>')
        refused('refs/tags/candidate/v0.042.0', good, 'the ref is not refs/tags/candidate/v<V>')
        refused('refs/tags/candidate/v0.0.0', good, 'the ref is not refs/tags/candidate/v<V>')
        refused('refs/tags/candidate/v' + V, good[:12], 'the commit is not a full 40-hex SHA')
        refused('refs/tags/candidate/v' + V, good.upper(), 'the commit is not a full 40-hex SHA')
        refused('refs/tags/candidate/v' + V, side, 'the candidate ref does not resolve directly to the commit')
        refused('refs/tags/candidate/v0.44.0', good, 'the candidate ref does not resolve directly to the commit')
        refused('refs/tags/candidate/v0.43.0', side, "the commit is not on main's first-parent chain")
        refused('refs/tags/candidate/v0.45.0', good, 'Cargo version 0.42.0 at the commit is not 0.45.0')
        refused('refs/tags/candidate/v0.46.0', good, 'the candidate ref does not resolve directly to the commit')

        # a reserved or released version never builds again
        git(repo, 'tag', 'reserve/v' + V, good)
        refused('refs/tags/candidate/v' + V, good,
                'v0.42.0 is already reserved or released; a retry reuses its reserved candidate and never rebuilds')
        git(repo, 'tag', '-d', 'reserve/v' + V)
        git(repo, 'tag', 'v' + V, good)
        refused('refs/tags/candidate/v' + V, good,
                'v0.42.0 is already reserved or released; a retry reuses its reserved candidate and never rebuilds')
        git(repo, 'tag', '-d', 'v' + V)

        # the target policy at S is exactly the historical pair or the Release 1 triple, in manifest order
        (repo / 'release-keys').mkdir()
        refusal = ('the target policy at the commit is not exactly aarch64-apple-darwin and '
                   'x86_64-unknown-linux-gnu or aarch64-apple-darwin, x86_64-pc-windows-msvc, '
                   'x86_64-unknown-linux-gnu')
        for minor, targets, accepted in [(47, [MAC, LINUX, WINDOWS], False), (48, [MAC, LINUX], True),
                                         (49, [MAC, WINDOWS, LINUX], True), (50, [LINUX, MAC], False),
                                         (51, [MAC, WINDOWS], False), (52, [MAC, WINDOWS, LINUX, 'x86_64-unknown-freebsd'], False)]:
            (repo / 'release-keys/policy.json').write_text(json.dumps({'targets': targets}))
            git(repo, 'add', 'release-keys/policy.json')
            git(repo, 'commit', '-q', '-m', 'policy')
            version = '0.' + str(minor) + '.0'
            commit_version(repo, version, 'bump')
            wide = git(repo, 'rev-parse', 'HEAD')
            git(repo, 'tag', 'candidate/v' + version, wide)
            if accepted:
                CANDIDATE.check_ref(repo, 'refs/tags/candidate/v' + version, wide, 'refs/heads/main')
            else:
                refused('refs/tags/candidate/v' + version, wide, refusal)

        # the build receipt keeps S
        archive = self.archives[LINUX]
        receipt = CANDIDATE.build_receipt(version=V, commit=good, target=LINUX, run_id=BUILD_RUN_ID,
                                          run_attempt=ATTEMPT, archive_name=CANDIDATE.archive_name(V, LINUX),
                                          archive_bytes=archive, sources=[])
        self.assertEqual(receipt['commit'], good)
        self.assertEqual(receipt['archive'], {'name': CANDIDATE.archive_name(V, LINUX),
                                              'sha256': sha(archive), 'size': len(archive)})
        self.assertTrue(CANDIDATE.canonical(receipt).endswith(b'}\n'))
        self.assertEqual(CANDIDATE.canonical(receipt), CANDIDATE.canonical(json.loads(CANDIDATE.canonical(receipt))))

    def test_rsig4_manifest_is_exactly_the_packaged_archives(self):
        candidate, out = self.assemble({MAC: self.build_input(MAC), LINUX: self.build_input(LINUX)})
        names = sorted([CANDIDATE.archive_name(V, MAC), CANDIDATE.archive_name(V, LINUX)])
        manifest = ''.join(sha(self.archives[t]) + '  ' + CANDIDATE.archive_name(V, t) + '\n'
                           for t in (MAC, LINUX)).encode()
        self.assertEqual((out / 'SHA256SUMS').read_bytes(), manifest)
        self.assertEqual(sorted(p.name for p in out.iterdir()), sorted(names + ['SHA256SUMS', 'candidate.json']))
        for target in (MAC, LINUX):
            self.assertEqual((out / CANDIDATE.archive_name(V, target)).read_bytes(), self.archives[target])
        self.assertEqual(candidate['manifest_sha256'], sha(manifest))
        self.assertEqual(candidate['artifacts'], [{'name': CANDIDATE.archive_name(V, t), 'sha256': sha(self.archives[t]),
                                                   'size': len(self.archives[t])} for t in (MAC, LINUX)])
        self.assertEqual((out / 'candidate.json').read_bytes(), CANDIDATE.canonical(candidate))
        self.assertEqual([b['target'] for b in candidate['builds']], [MAC, LINUX])
        mac = candidate['builds'][0]
        self.assertEqual(mac['artifact']['id'], 100)
        self.assertEqual(mac['artifact']['name'], 'rdy-candidate-' + MAC + '-a2')
        self.assertTrue(re.fullmatch('sha256:[0-9a-f]{64}', mac['artifact']['digest']))
        self.assertEqual(mac['fast_gate'], FAST_GATE)
        self.assertEqual((candidate['run_id'], candidate['run_attempt'], candidate['commit'], candidate['version']),
                         (RUN_ID, ATTEMPT, S, V))

        def refused(inputs, reason):
            with self.assertRaises(ControllerError) as caught:
                self.assemble(inputs, self.tmp / ('out-' + str(len(list(self.tmp.iterdir())))))
            self.assertEqual(str(caught.exception), reason)

        good_linux = self.build_input(LINUX)
        refused({MAC: self.build_input(MAC)}, 'the candidate needs exactly the aarch64-apple-darwin and '
                'x86_64-unknown-linux-gnu builds')
        refused({MAC: self.build_input(MAC), LINUX: good_linux, 'x86_64-pc-windows-msvc': good_linux},
                'the candidate needs exactly the aarch64-apple-darwin and x86_64-unknown-linux-gnu builds')
        folder, ident, digest = self.build_input(MAC)
        refused({MAC: (folder, ident, 'sha256:' + 'c' * 64), LINUX: good_linux},
                'the aarch64-apple-darwin artifact does not match its artifact digest')
        refused({MAC: (folder, 0, digest), LINUX: good_linux}, 'the aarch64-apple-darwin artifact id is not a positive integer')
        refused({MAC: (folder, ident, digest[7:].upper()), LINUX: good_linux},
                'the aarch64-apple-darwin artifact digest is not sha256:<64 hex>')
        (folder / 'second.zip').write_bytes(b'x')
        refused({MAC: (folder, ident, digest), LINUX: good_linux},
                'the aarch64-apple-darwin download is not exactly one artifact file')
        refused({MAC: self.build_input(MAC, extra=[('SHA256SUMS.sig', b'test signature')]), LINUX: good_linux},
                'the aarch64-apple-darwin artifact is not exactly its archive and build receipt')
        refused({MAC: self.build_input(MAC, name='rdy-' + V + '-' + MAC + '.tar.gz'), LINUX: good_linux},
                'the aarch64-apple-darwin artifact is not exactly its archive and build receipt')
        archive = self.archives[MAC]
        for change, reason in [
                ({'commit': 'b' * 40}, 'the aarch64-apple-darwin build receipt does not match commit'),
                ({'version': '0.43.0'}, 'the aarch64-apple-darwin build receipt does not match version'),
                ({'target': LINUX}, 'the aarch64-apple-darwin build receipt does not match target'),
                # an earlier attempt of this run is a reused build; a later one, zero or a bool is not
                ({'run_attempt': 3}, 'the aarch64-apple-darwin build receipt does not match run_attempt'),
                ({'run_attempt': 0}, 'the aarch64-apple-darwin build receipt does not match run_attempt'),
                ({'run_attempt': True}, 'the aarch64-apple-darwin build receipt does not match run_attempt'),
                ({'run_id': 1}, 'the aarch64-apple-darwin build receipt does not match run_id'),
                ({'archive': {'name': CANDIDATE.archive_name(V, MAC), 'sha256': 'd' * 64, 'size': len(archive)}},
                 'the aarch64-apple-darwin archive does not match its build receipt'),
                ({'archive': {'name': CANDIDATE.archive_name(V, MAC), 'sha256': sha(archive), 'size': 1}},
                 'the aarch64-apple-darwin archive does not match its build receipt'),
                ({'host_paths': 1}, 'the aarch64-apple-darwin build receipt does not match host_paths'),
                # the counts are the gate run's, never a build's
                ({'fast_gate': dict(FAST_GATE)}, "unknown field 'fast_gate'"),
                ({'schema': 1}, 'the aarch64-apple-darwin build receipt does not match schema'),
                ({'archived': True}, "unknown field 'archived'; did you mean 'archive'?"),
                ({'zzz': 1}, "unknown field 'zzz'")]:
            receipt = build_receipt(MAC, archive, **change)
            refused({MAC: self.build_input(MAC, receipt=receipt), LINUX: good_linux}, reason)
        missing = build_receipt(MAC, archive)
        del missing['sources']
        refused({MAC: self.build_input(MAC, receipt=missing), LINUX: good_linux}, "missing field 'sources'")
        duplicate = CANDIDATE.canonical(build_receipt(MAC, archive)).replace(b'{"archive"', b'{"schema":1,"archive"', 1)
        folder = self.tmp / 'dup'
        folder.mkdir()
        digest = artifact_zip(folder / 'a.zip', [(CANDIDATE.archive_name(V, MAC), archive),
                                                 ('build-' + MAC + '.json', duplicate)])
        refused({MAC: (folder, 100, digest), LINUX: good_linux}, "duplicate field 'schema'")
        # the same artifact twice is not two builds
        refused({MAC: self.build_input(MAC, artifact_id=7), LINUX: self.build_input(LINUX, artifact_id=7)},
                'two builds share one artifact id')
        # nothing is left in a refused output
        self.assertFalse(any(p.name.startswith('out-') and any(p.iterdir()) for p in self.tmp.iterdir()
                             if p.is_dir()))
        # an existing output directory is never reused
        with self.assertRaises(ControllerError) as caught:
            self.assemble({MAC: self.build_input(MAC), LINUX: self.build_input(LINUX)}, out)
        self.assertEqual(str(caught.exception), 'the output directory already exists')

    def test_r59022_gate_counts_accepts_a_linked_retried_pass(self):
        """A pass that needed a retry counts when each retried binary has a flake issue link: the
        failed test of the first run moves to passed, and nothing is skipped."""
        workspace = {'name': 'workspace tests', 'pass': False,
                     'detail': '120 passed, 1 failed, 3 ignored, 0 skipped'}
        gates = gate_report_value()['gates'][:1] + [workspace] + gate_report_value()['gates'][2:]
        retried = [{'binary': 'rdy-store/test/sync', 'ok': True, 'exit': 'exit 0', 'passed': 9,
                    'failed': 0, 'secs': 2.5, 'flake_issue': 'flake-7'},
                   {'binary': 'rdy-qa/test/cli', 'ok': True, 'exit': 'exit 0', 'passed': 4,
                    'failed': 0, 'secs': 1.5, 'flake_issue': 'f.8_a-b'}]
        counts = CANDIDATE.fast_gate_counts(gate_report(gates=gates, retried=retried), S)
        self.assertEqual(counts, {'passed': FAST_GATE['passed'] + 1, 'failed': 0,
                                  'ignored': FAST_GATE['ignored'], 'prerequisite_skipped': 0})
        # an empty or absent retried list changes nothing
        self.assertEqual(CANDIDATE.fast_gate_counts(gate_report(retried=[]), S), FAST_GATE)
        self.assertEqual(CANDIDATE.fast_gate_counts(gate_report(), S), FAST_GATE)
        # a retry never hides a prerequisite skip
        skipped = [{'name': 'cli', 'passed': 3, 'failed': 0, 'ignored': 0, 'skipped': 2}]
        with self.assertRaises(ControllerError) as caught:
            CANDIDATE.fast_gate_counts(gate_report(gates=gates, retried=retried, areas=skipped), S)
        self.assertEqual(str(caught.exception), 'the native fast gate did not pass with every prerequisite')
        # a first-run failure with no retry still refuses, as before
        with self.assertRaises(ControllerError) as caught:
            CANDIDATE.fast_gate_counts(gate_report(gates=gates), S)
        self.assertEqual(str(caught.exception), 'the native fast gate did not pass with every prerequisite')

    def test_r59022_gate_counts_refuses_a_retried_pass_without_a_link(self):
        link = 'the native fast gate passed only on a retry, and a retried binary has no flake issue link'
        good = {'binary': 'rdy-qa/test/cli', 'ok': True, 'exit': 'exit 0', 'passed': 4, 'failed': 0,
                'secs': 1.5, 'flake_issue': 'flake-7'}
        missing = {k: v for k, v in good.items() if k != 'flake_issue'}
        for row in [dict(good, flake_issue=None), dict(good, flake_issue=''), missing,
                    dict(good, flake_issue='-flake'), dict(good, flake_issue='a b'),
                    dict(good, flake_issue='x' * 65), dict(good, flake_issue=7),
                    dict(good, flake_issue='flake-7\n')]:
            # one linked row does not cover a second, unlinked one
            for retried in ([row], [good, row]):
                with self.subTest(row=row, rows=len(retried)):
                    with self.assertRaises(ControllerError) as caught:
                        CANDIDATE.fast_gate_counts(gate_report(retried=retried), S)
                    self.assertEqual(str(caught.exception), link)
        # a row that did not pass is no pass
        for row in [dict(good, ok=False), dict(good, failed=1)]:
            with self.subTest(row=row):
                with self.assertRaises(ControllerError) as caught:
                    CANDIDATE.fast_gate_counts(gate_report(retried=[row]), S)
                self.assertEqual(str(caught.exception), 'the native fast gate did not pass')
        # a malformed list is the malformed report
        for retried in ('cli', {'binary': 'x'}, ['cli'], [None], [dict(good, ok='yes')], [dict(good, failed='0')]):
            with self.subTest(retried=retried):
                with self.assertRaises(ControllerError) as caught:
                    CANDIDATE.fast_gate_counts(gate_report(retried=retried), S)
                self.assertEqual(str(caught.exception), 'the native fast gate report is malformed')

    def test_rsig4_native_jobs_are_required_and_report_counts(self):
        counts = CANDIDATE.fast_gate_counts(gate_report(), S)
        self.assertEqual(counts, FAST_GATE)
        for change, reason in [
                ({'pass': False}, 'the native fast gate did not pass'),
                ({'dirty': True}, 'the native fast gate ran on a changed tree'),
                ({'revision': 'b' * 9}, 'the native fast gate ran on another commit'),
                ({'revision': 'unknown'}, 'the native fast gate ran on another commit'),
                ({'areas': [{'name': 'cli', 'passed': 3, 'failed': 1, 'ignored': 0, 'skipped': 0}]},
                 'the native fast gate did not pass with every prerequisite'),
                ({'areas': [{'name': 'cli', 'passed': 3, 'failed': 0, 'ignored': 0, 'skipped': 2}]},
                 'the native fast gate did not pass with every prerequisite'),
                ({'gates': [], 'areas': []}, 'the native fast gate ran no test'),
                ({'areas': [{'name': 'cli', 'passed': -1, 'failed': 0, 'ignored': 0, 'skipped': 0}]},
                 'the native fast gate report is malformed'),
                ({'gates': [{'name': 'workspace tests', 'pass': True, 'detail': '1 passed, 0 failed'}]},
                 'the native fast gate report is malformed')]:
            with self.assertRaises(ControllerError) as caught:
                CANDIDATE.fast_gate_counts(gate_report(**change), S)
            self.assertEqual(str(caught.exception), reason)
        with self.assertRaises(ControllerError) as caught:
            CANDIDATE.fast_gate_counts(b'{"pass": true, "pass": true}', S)
        self.assertEqual(str(caught.exception), "duplicate field 'pass'")

        jobs = workflow_jobs(WORKFLOW)
        self.assertEqual(sorted(jobs), ['assemble', 'budget', 'check', 'install-linux', 'install-mac',
                                        'install-windows', 'publish', 'sign'])
        self.assertIn('\npermissions: {}\n', WORKFLOW)
        self.assertNotIn('continue-on-error', WORKFLOW)
        # The one publisher App secret, its key, is named once, in the publish job only (its own pin is below).
        self.assertEqual(re.findall(r'secrets\.[A-Z_]+', WORKFLOW),
                         ['secrets.RDY_RELEASE_PUBLISHER_APP_PRIVATE_KEY'])
        for job, block in jobs.items():
            self.assertEqual('secrets.' in block, job == 'publish', job)
        # Only the sign job holds an OIDC token, and it alone removes that token in an always() step.
        for job, block in jobs.items():
            if job != 'sign':
                self.assertNotIn('id-token', str(block), job)
                self.assertNotIn('always()', str(block), job)
        self.assertNotIn('actions: write', WORKFLOW)
        self.assertRegex(WORKFLOW, r'push:\n    tags: \["candidate/v\*"\]\n')
        built = BUILD_WORKFLOW.read_text()
        self.assertNotIn('continue-on-error', built)
        for text in (WORKFLOW, built):
            for line in text.splitlines():
                if line.strip().startswith('- uses:') or line.strip().startswith('uses:'):
                    self.assertRegex(line, r'uses: [\w./-]+@[0-9a-f]{40} # v')
        # The build jobs run no test (plan Task 1): they build from git archive on the push of S, beside the gate,
        # and need nothing of another run; 50 minutes is the hang guard, not a budget verdict.
        builds = build_jobs()
        for name, runner in (('build-mac', 'macos-26'), ('build-linux', 'ubuntu-26.04')):
            job = builds[name]
            self.assertIn('    runs-on: ' + runner + '\n', job)
            self.assertIn('    timeout-minutes: 50\n', job)
            self.assertIn('    permissions:\n      contents: read\n    env:\n', job)
            self.assertIn('candidate.py build-version', job)
            self.assertIn('candidate.py build ', job)
            self.assertIn('persist-credentials: false', job)
            self.assertIn('rustup toolchain install 1.99.0 --profile minimal\n', job)
            target = MAC if name == 'build-mac' else LINUX
            self.assertIn('--target ' + target, job)
            self.assertIn('name: rdy-candidate-' + target + '-a${{ github.run_attempt }}', job)
            self.assertIn('if-no-files-found: error', job)
        windows = builds['build-windows']
        self.assertIn('    runs-on: windows-2025\n', windows)
        self.assertIn('    timeout-minutes: 50\n', windows)
        self.assertIn('    permissions:\n      contents: read\n    env:\n', windows)
        self.assertIn('actions/setup-python@5fda3b95a4ea91299a34e894583c3862153e4b97 # v7.0.0', windows)
        self.assertIn('python-version: "3.13"', windows)
        self.assertIn('rustup toolchain install 1.99.0 --profile minimal\n', windows)
        for word in ('/usr/bin/python3', 'python3', 'bash', ' sh ', '/tmp', '$RUNNER_TEMP', '$GITHUB_', '&&'):
            self.assertNotIn(word, windows, word)
        self.assertEqual(windows.count('shell: pwsh'), windows.count('        run:'))
        self.assertIn('--target x86_64-pc-windows-msvc', windows)
        self.assertIn('persist-credentials: false', windows)
        self.assertIn('name: rdy-candidate-x86_64-pc-windows-msvc-a${{ github.run_attempt }}', windows)
        self.assertIn('if-no-files-found: error', windows)
        for name in ('build-mac', 'build-linux', 'build-windows'):
            job = builds[name]
            # No test, gate, lint or qa report step is left in a build job.
            for word in ('cargo qa', 'windows_gate', 'windows_report', 'gate-counts', 'clippy', 'rustfmt',
                         'setup-node', 'qa-report', 'Test parser', 'diff --exit-code', 'if: failure()'):
                self.assertNotIn(word, job, (name, word))
            # No tag and no main commit exist at the push, and the gate has not passed: nothing is read of either.
            for word in ('check-ref', 'fast-gate', '--fast-gate', 'download-artifact'):
                self.assertNotIn(word, job, (name, word))
            self.assertLess(job.index('candidate.py build-version'), job.index('candidate.py build '))
        assemble = jobs['assemble']
        self.assertIn('    needs: [check]\n', assemble)
        self.assertIn('    timeout-minutes: 1\n', assemble)
        self.assertIn('    permissions:\n      actions: read\n      contents: read\n', assemble)
        self.assertEqual(assemble.count('skip-decompress: true'), 3)
        self.assertEqual(assemble.count('digest-mismatch: error'), 6)
        # each build by the id the check job chose, out of the build run, with the digest check
        for name, target in (('mac', MAC), ('windows', WINDOWS), ('linux', LINUX)):
            step = ('          artifact-ids: ${{ needs.check.outputs.build_' + name + '_id }}\n'
                    '          run-id: ${{ needs.check.outputs.build_run_id }}\n'
                    '          github-token: ${{ github.token }}\n'
                    '          path: ${{ runner.temp }}/in/' + target + '\n'
                    '          skip-decompress: true\n'
                    '          digest-mismatch: error\n')
            self.assertIn(step, assemble)
            self.assertIn('${{ needs.check.outputs.build_' + name + '_digest }}', assemble)
            # the gate run's counts of the target, by name out of that run
            counts = ('          name: fast-gate-' + target + '\n'
                      '          run-id: ${{ needs.check.outputs.gate_run_id }}\n'
                      '          github-token: ${{ github.token }}\n'
                      '          path: ${{ runner.temp }}/gate/' + target + '\n'
                      '          digest-mismatch: error\n')
            self.assertIn(counts, assemble)
            self.assertIn('--fast-gate "' + target + '=$RUNNER_TEMP/gate/' + target + '/fast-gate.json"', assemble)
        self.assertEqual(assemble.count('download-artifact@'), 6)
        for argument in ('--gate-run-id "$GATE_RUN_ID"', '--build-run-id "$BUILD_RUN_ID"',
                         '--build-run-attempt "$BUILD_RUN_ATTEMPT"'):
            self.assertIn(argument, assemble)
        self.assertIn('candidate.py assemble', assemble)
        self.assertIn('--source "$GITHUB_WORKSPACE"', assemble)
        self.assertIn('--input "x86_64-pc-windows-msvc=', assemble)
        self.assertIn('name: rdy-candidate-a${{ github.run_attempt }}', assemble)
        check = jobs['check']
        self.assertIn('    timeout-minutes: 1\n', check)
        self.assertIn('    permissions:\n      actions: read\n      contents: read\n', check)
        self.assertIn('candidate.py check-ref', check)
        self.assertIn('gate_run_id: ${{ steps.gate.outputs.gate_run_id }}\n', check)
        for output in ['build_run_id', 'build_run_attempt'] + [
                kind + '_' + name + '_' + what for kind in ('build', 'checker') for name in ('mac', 'linux', 'windows')
                for what in ('id', 'digest')]:
            self.assertIn('      ' + output + ': ${{ steps.build.outputs.' + output + ' }}\n', check)
        self.assertIn('scripts/release/gate_budget.py build-run --version "$VERSION" --commit "$COMMIT"', check)
        self.assertLess(check.index('gate_budget.py gate-run'), check.index('gate_budget.py build-run'))
        self.assertIn('scripts/release/gate_budget.py gate-run --version "$VERSION" --commit "$COMMIT"', check)
        self.assertIn('GITHUB_TOKEN: ${{ github.token }}\n', check)
        self.assertLess(check.index('candidate.py check-ref'), check.index('gate_budget.py gate-run'))
        self.assertIn('    timeout-minutes: 1\n', jobs['sign'])
        self.assertIn('fetch-depth: 0', jobs['check'])
        self.assertIn('group: rdy-core-candidate-${{ github.ref }}\n  cancel-in-progress: false\n', WORKFLOW)
        self.assertNotIn('rdy-core-release-authority', WORKFLOW)
        self.assertNotIn('rehearse', WORKFLOW)

    def test_fac1007_publish_is_the_last_job_and_needs_every_other_to_succeed(self):
        jobs = workflow_jobs(WORKFLOW)
        self.assertEqual(list(jobs)[-1], 'publish')
        publish = jobs['publish']
        others = [job for job in jobs if job != 'publish']
        self.assertEqual(len(others), 7)
        needs = re.search(r'^    needs: \[(.*)\]$', publish, re.M).group(1).split(', ')
        self.assertEqual(sorted(needs), sorted(others))
        # an explicit success check on each of them, and never a cancelled run: a skipped or failed job stops it
        results = ' && '.join("needs." + name + ".result == 'success'" for name in needs)
        self.assertEqual(re.search(r'^    if: (.*)$', publish, re.M).group(1), '${{ !cancelled() && ' + results + ' }}')
        self.assertNotIn('always()', publish)
        self.assertNotIn('continue-on-error', publish)
        self.assertIn('    name: Publish release\n', publish)
        self.assertIn('    runs-on: ubuntu-24.04\n', publish)
        self.assertIn('    # a hang guard, not a budget verdict\n    timeout-minutes: 15\n', publish)
        self.assertIn('    environment: release\n    permissions:\n      contents: read\n    env:\n', publish)
        self.assertNotIn('id-token', publish)
        self.assertNotIn('write', publish.replace('permission-contents: write', ''))
        # only publish runs in the release environment: its deployment policy admits the candidate tag
        for job, block in jobs.items():
            self.assertEqual('    environment: release\n' in block, job == 'publish', job)
        self.assertEqual(WORKFLOW.count('contents: write'), 1)
        # VERSION and COMMIT come from the check job through env, never as an expression in a shell word
        self.assertIn('    env:\n      COMMIT: ${{ needs.check.outputs.commit }}\n'
                      '      VERSION: ${{ needs.check.outputs.version }}\n    steps:\n', publish)
        self.assertEqual(re.findall(r'uses: (\S+)', publish), [
            'actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1',
            'actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333',
            'actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333',
            'actions/create-github-app-token@fee1f7d63c2ff003460e3d139729b119787bc349'])
        self.assertIn('        with:\n          ref: ${{ needs.check.outputs.commit }}\n'
                      '          persist-credentials: false\n', publish)
        self.assertIn('          artifact-ids: ${{ needs.assemble.outputs.artifact_id }}\n'
                      '          path: ${{ runner.temp }}/candidate\n          merge-multiple: true\n'
                      '          digest-mismatch: error\n', publish)
        self.assertIn('          artifact-ids: ${{ needs.sign.outputs.signature_artifact_id }}\n'
                      '          path: ${{ runner.temp }}/signature\n          merge-multiple: true\n'
                      '          digest-mismatch: error\n', publish)
        self.assertEqual(publish.count('digest-mismatch: error'), 2)
        # the App token: minted by the pinned action, for contents: write, from the environment's App id variable
        # and its key secret
        self.assertIn('        id: token\n        uses: actions/create-github-app-token@fee1f7d63c2ff003460e3d139729b119787bc349'
                      ' # v2, checked 2026-10-31\n        with:\n'
                      '          app-id: ${{ vars.RDY_RELEASE_PUBLISHER_APP_ID }}\n'
                      '          private-key: ${{ secrets.RDY_RELEASE_PUBLISHER_APP_PRIVATE_KEY }}\n'
                      '          permission-contents: write\n', publish)
        # the App id variable is read once in the workflow, and only in the publish job
        self.assertEqual(WORKFLOW.count('vars.RDY_RELEASE_PUBLISHER_APP_ID'), 1)
        self.assertEqual(publish.count('vars.RDY_RELEASE_PUBLISHER_APP_ID'), 1)
        # the token reaches the script through env only
        self.assertEqual(publish.count('steps.token.outputs.token'), 1)
        self.assertIn('        env:\n          GH_TOKEN: ${{ steps.token.outputs.token }}\n        run: >-\n', publish)
        run = publish[publish.index('        run: >-\n'):]
        self.assertNotIn('${{', run)
        self.assertNotIn('GH_TOKEN', run)
        self.assertIn('/usr/bin/python3 -I -B scripts/ci/release_publish.py publish --version "$VERSION" '
                      '--commit "$COMMIT"', run)
        self.assertIn('--candidate "$RUNNER_TEMP/candidate"', run)
        self.assertIn('--source "$GITHUB_WORKSPACE" --summary "$GITHUB_STEP_SUMMARY"', run)
        # the script reads the candidate and the signature by the folders that the two downloads fill
        self.assertEqual(run.count('"$RUNNER_TEMP"/signature/*'), 1)
        # the rest of the file is the base's: the trigger, the lane and the one signing job
        self.assertIn('name: release-candidate\non:\n  push:\n    tags: ["candidate/v*"]\npermissions: {}\n'
                      'concurrency:\n  group: rdy-core-candidate-${{ github.ref }}\n  cancel-in-progress: false\njobs:\n',
                      WORKFLOW)
        self.assertEqual(hashlib.sha256(jobs['sign'].encode()).hexdigest(), BASE_SIGN_JOB_SHA256)
        self.assertEqual(jobs['sign'].count('\n'), 56)
        self.assertIn('    environment: release-sign-ci\n', jobs['sign'])

    def test_r6201_failed_job_rerun_keeps_earlier_receipts(self):
        # A rerun of the failed jobs of the build run on the Release 1 path (three targets, schema 3): the macOS
        # build passed in attempt 1 and was copied, Linux built again in attempt 2 and Windows in attempt 3.
        self.archives = {t: release_archive(t, preview=False) for t in (MAC, WINDOWS, LINUX)}
        source = self.tmp / 'source'
        source.mkdir()
        ids = {MAC: 100, WINDOWS: 300, LINUX: 200}

        def input_for(which, attempt, archive=None, **change):
            name = CANDIDATE.release_archive_name(V, which)
            data = self.archives[which]
            receipt = build_receipt(which, data, run_attempt=attempt,
                                    archive={'name': name, 'sha256': sha(data), 'size': len(data)})
            receipt.update(change)
            if archive is not None:
                self.archives[which] = archive
            try:
                return self.build_input(which, receipt=receipt, name=name, artifact_id=ids[which])
            finally:
                self.archives[which] = data

        def assemble(inputs, out):
            runs = dict(release_runs(self.tmp, (MAC, WINDOWS, LINUX)), build_run_attempt=3)
            return CANDIDATE.assemble(inputs, version=V, commit=S, run_id=RUN_ID, run_attempt=1, out=out,
                                      source=source, **runs)

        attempts = {MAC: 1, WINDOWS: 3, LINUX: 2}
        record = assemble({t: input_for(t, a) for t, a in attempts.items()}, self.tmp / 'candidate')
        # the candidate keeps the assembly attempt; each build artifact keeps the attempt that built it
        self.assertEqual((record['schema'], record['run_id'], record['run_attempt'], record['build_run_id']),
                         (3, RUN_ID, 1, BUILD_RUN_ID))
        self.assertEqual([(b['target'], b['artifact']['id'], b['artifact']['name']) for b in record['builds']],
                         [(MAC, 100, 'rdy-candidate-' + MAC + '-a1'), (WINDOWS, 300, 'rdy-candidate-' + WINDOWS + '-a3'),
                          (LINUX, 200, 'rdy-candidate-' + LINUX + '-a2')])
        self.assertEqual([f['name'] for f in record['artifacts']], CANDIDATE.release_files(V, False))
        out = self.tmp / 'candidate'
        self.assertEqual(CANDIDATE.load_release_candidate((out / 'candidate.json').read_bytes()), record)
        for target in (MAC, WINDOWS, LINUX):
            self.assertEqual((out / CANDIDATE.release_archive_name(V, target)).read_bytes(), self.archives[target])

        def refused(which, reason, attempt=None, archive=None, **change):
            inputs = {t: input_for(t, a) for t, a in attempts.items()}
            inputs[which] = input_for(which, attempts[which] if attempt is None else attempt, archive, **change)
            with self.assertRaises(ControllerError) as caught:
                assemble(inputs, self.tmp / ('out-' + str(len(list(self.tmp.iterdir())))))
            self.assertEqual(str(caught.exception), reason)

        refused(MAC, 'the aarch64-apple-darwin build receipt does not match commit', commit='b' * 40)
        refused(LINUX, 'the x86_64-unknown-linux-gnu build receipt does not match run_id', run_id=BUILD_RUN_ID + 1)
        refused(MAC, 'the aarch64-apple-darwin build receipt does not match target', target=LINUX)
        refused(WINDOWS, 'the x86_64-pc-windows-msvc build receipt does not match run_attempt', attempt=4)
        refused(LINUX, 'the x86_64-unknown-linux-gnu build receipt does not match run_attempt', attempt=-1)
        refused(MAC, 'the aarch64-apple-darwin archive does not match its build receipt',
                archive=release_archive(MAC, b'another binary', preview=False))
        self.assertFalse(any(p.name.startswith('out-') and any(p.iterdir()) for p in self.tmp.iterdir()
                             if p.is_dir()))

    def test_r6201_native_guards_are_thirty_minutes(self):
        builds = build_jobs()
        jobs = workflow_jobs(WORKFLOW)
        for name, target, runner in (('build-mac', MAC, 'macos-26'), ('build-linux', LINUX, 'ubuntu-26.04'),
                                     ('build-windows', WINDOWS, 'windows-2025')):
            with self.subTest(job=name):
                job = builds[name]
                self.assertIn('    name: Native candidate (' + target + ')\n', job)
                self.assertIn('    runs-on: ' + runner + '\n', job)
                self.assertIn('    timeout-minutes: 50\n', job)
                # the builds wait for no job: the gate's counts and the tag come later
                self.assertNotIn('needs:', job)
                # the install checker is built in its own job, beside this one (r64012 pins it there)
                self.assertNotIn('qa-release-install', job)
                self.assertEqual(job.count('path: ${{ runner.temp }}/candidate-out\n'), 1)
        for name, target, runner, build in (('install-mac', MAC, 'macos-26', 'checker-mac'),
                                            ('install-linux', LINUX, 'ubuntu-26.04', 'checker-linux'),
                                            ('install-windows', WINDOWS, 'windows-2025', 'checker-windows')):
            with self.subTest(job=name):
                job = jobs[name]
                self.assertIn('    name: Native install (' + target + ')\n', job)
                self.assertIn('    runs-on: ' + runner + '\n', job)
                self.assertIn('    timeout-minutes: 30\n', job)
                self.assertIn('    needs: [check, assemble, sign]\n', job)
                self.assertIn("    if: ${{ !cancelled() && needs.sign.result == 'success' }}\n", job)
                self.assertIn('    permissions:\n      actions: read\n      contents: read\n', job)
                self.assertNotIn('environment:', job)
                # the signed candidate, its signature and the checker, each by artifact id with a digest check
                self.assertEqual(job.count('digest-mismatch: error'), 3)
                self.assertIn('artifact-ids: ${{ needs.assemble.outputs.artifact_id }}', job)
                self.assertIn('artifact-ids: ${{ needs.sign.outputs.signature_artifact_id }}', job)
                self.assertIn(checker_download(build), job)
                self.assertIn('rdy-' + ('$env:VERSION' if target == WINDOWS else '$VERSION') + '-' + target + '.tar.gz',
                              job)
                if target == WINDOWS:
                    # the checker's flags are in the shared install script (r6506 pins its call)
                    self.assertIn('-Version $env:VERSION', job)
                    self.assertIn('-Commit $env:COMMIT', job)
                    continue
                self.assertIn('--target ' + target, job)
                self.assertIn('--version "$VERSION"', job)
                self.assertIn('--commit "$COMMIT"', job)
        self.assertIn('signature_artifact_id: ${{ steps.signature.outputs.artifact-id }}', jobs['sign'])
        # the assembly reads the same three build artifacts as before: the candidate is unchanged
        self.assertNotIn('checker', jobs['assemble'])

    def test_r64012_the_checker_builds_beside_the_candidate(self):
        # The install checker is built in its own job per target, beside the archive builds: it never shares
        # a job with a candidate build.
        jobs = build_jobs()
        self.assertEqual(sorted(jobs), sorted(['build-linux', 'build-mac', 'build-windows', 'checker-linux',
                                               'checker-mac', 'checker-windows']))
        for name, target, runner, binary in (('checker-mac', MAC, 'macos-26', 'qa-release-install'),
                                             ('checker-linux', LINUX, 'ubuntu-26.04', 'qa-release-install'),
                                             ('checker-windows', WINDOWS, 'windows-2025', 'qa-release-install.exe')):
            with self.subTest(job=name):
                job = jobs[name]
                self.assertIn('    name: Install checker (' + target + ')\n', job)
                self.assertNotIn('needs:', job)
                self.assertIn('    runs-on: ' + runner + '\n', job)
                self.assertIn('    # a hang guard, not a budget verdict: the budget job measures the time\n'
                              '    timeout-minutes: 50\n', job)
                self.assertIn('    permissions:\n      contents: read\n    env:\n', job)
                self.assertIn('ref: ${{ github.sha }}\n', job)
                self.assertIn('persist-credentials: false', job)
                self.assertIn('rustup toolchain install 1.99.0 --profile minimal\n', job)
                # the gate profile since r690g (its own pin below): the checker sets no signed byte
                self.assertIn('run: cargo build --locked --profile gate -p rdy-qa --bin qa-release-install\n', job)
                self.assertIn('name: rdy-checker-' + target + '-a${{ github.run_attempt }}\n', job)
                self.assertIn('path: target/gate/' + binary + '\n', job)
                self.assertIn('if-no-files-found: error', job)
                self.assertIn('retention-days: 90', job)
                for env in ('CARGO_PROFILE_DEV_DEBUG: "0"', 'CARGO_PROFILE_TEST_DEBUG: "0"', 'CARGO_INCREMENTAL: "0"',
                            'COMMIT: ${{ github.sha }}'):
                    self.assertIn('      ' + env + '\n', job)
                # no candidate step, no candidate output, no token, no download
                for word in ('candidate.py', 'candidate-out', 'id-token', 'download-artifact', 'actions: read',
                             'github.token', 'secrets.'):
                    self.assertNotIn(word, job, word)
        self.assertIn('Free disk space', jobs['checker-linux'])
        self.assertIn('rustup default 1.99.0', jobs['checker-windows'])
        self.assertEqual(jobs['checker-windows'].count('shell: pwsh'), jobs['checker-windows'].count('        run:'))
        for name in ('checker-mac', 'checker-linux'):
            self.assertIn('run: test "$(id -u)" -ne 0\n', jobs[name])
            self.assertIn('run: cargo fetch --locked\n', jobs[name])
        for name in ('build-mac', 'build-linux', 'build-windows'):
            with self.subTest(job=name):
                self.assertNotIn('qa-release-install', jobs[name])
                self.assertNotIn('checker', jobs[name])
        # the manifest and the signature never take a checker: the candidate is unchanged
        candidate = workflow_jobs(WORKFLOW)
        self.assertIn('    needs: [check]\n', candidate['assemble'])
        self.assertNotIn('checker', candidate['assemble'])
        self.assertNotIn('checker', candidate['sign'])

    def test_r64012_installs_take_their_targets_checker(self):
        jobs = workflow_jobs(WORKFLOW)
        for name, checker in (('install-mac', 'checker-mac'), ('install-linux', 'checker-linux'),
                              ('install-windows', 'checker-windows')):
            with self.subTest(job=name):
                job = jobs[name]
                self.assertIn('    needs: [check, assemble, sign]\n', job)
                self.assertIn(checker_download(checker), job)
                self.assertNotIn('build-', job)
                self.assertIn("    if: ${{ !cancelled() && needs.sign.result == 'success' }}\n", job)
                self.assertEqual(job.count('digest-mismatch: error'), 3)
                self.assertIn('artifact-ids: ${{ needs.assemble.outputs.artifact_id }}', job)
                self.assertIn('artifact-ids: ${{ needs.sign.outputs.signature_artifact_id }}', job)

    def test_r690g_checker_profile_keeps_all_install_checks(self):
        # The unsigned install checker builds in the gate profile: the release profile with less optimisation
        # and debug assertions and overflow checks on. It sets no byte of the signed archives, it is still
        # built from S on the target's own runner, and the install jobs run every check as before.
        jobs = dict(workflow_jobs(WORKFLOW), **build_jobs())
        for name, binary in (('checker-mac', 'qa-release-install'), ('checker-linux', 'qa-release-install'),
                             ('checker-windows', 'qa-release-install.exe')):
            with self.subTest(job=name):
                job = jobs[name]
                builds = [line for line in job.splitlines() if 'cargo build' in line]
                self.assertEqual(builds, ['        run: cargo build --locked --profile gate -p rdy-qa '
                                          '--bin qa-release-install'])
                self.assertEqual(re.findall(r'path: (\S+)', job), ['target/gate/' + binary])
                for word in ('--release', 'target/release', 'actions/cache', 'sccache', 'RUSTC_WRAPPER',
                             'CARGO_TARGET_DIR', 'download-artifact'):
                    self.assertNotIn(word, job, word)
                self.assertIn('ref: ${{ github.sha }}\n', job)
        # the gate profile is the release profile with every check the tests run under
        self.assertIsNotNone(tomllib, TOML_MISSING)
        profile = tomllib.loads((ROOT / 'Cargo.toml').read_text())['profile']['gate']
        self.assertEqual(profile, {'inherits': 'release', 'opt-level': 1, 'codegen-units': 256, 'debug': False,
                                   'incremental': False, 'debug-assertions': True, 'overflow-checks': True})
        # the signed archives keep the release profile: no native candidate job builds in the gate profile
        for name in ('build-mac', 'build-linux', 'build-windows'):
            self.assertNotIn('profile gate', jobs[name])
        # each install still runs the downloaded checker natively, with every flag, on the signed archive
        for name, target in (('install-mac', MAC), ('install-linux', LINUX)):
            with self.subTest(job=name):
                job = jobs[name]
                self.assertIn('chmod 700 "$RUNNER_TEMP/checker/qa-release-install"\n', job)
                self.assertIn('"$RUNNER_TEMP/checker/qa-release-install" --download "$work/download" '
                              '--signer-line "$line" \\\n'
                              '            --version "$VERSION" --commit "$COMMIT" --target ' + target + ' \\\n'
                              '            --unpack "$work/unpack" --prefix "$work/rdy-$VERSION"\n', job)
                self.assertNotIn('continue-on-error', job)
                self.assertNotIn('|| true', job)
        windows = jobs['install-windows']
        self.assertIn("& ./scripts/release/install-windows.ps1 -Download $download -Checker (Join-Path "
                      "$env:RUNNER_TEMP 'checker\\qa-release-install.exe') `\n"
                      "            -Version $env:VERSION -Commit $env:COMMIT -Work $work\n"
                      "          if ($LASTEXITCODE -ne 0) { exit 1 }\n", windows)
        self.assertNotIn('continue-on-error', windows)
        for name, checker in (('install-mac', 'checker-mac'), ('install-linux', 'checker-linux'),
                              ('install-windows', 'checker-windows')):
            self.assertIn('    needs: [check, assemble, sign]\n', jobs[name])
            self.assertIn(checker_download(checker), jobs[name])
            self.assertIn("    if: ${{ !cancelled() && needs.sign.result == 'success' }}\n", jobs[name])

    def test_r6506_candidate_and_proof_share_the_install_script(self):
        # The candidate's Windows install step and the hosted install proof run one script: the candidate puts
        # its three files into DOWNLOAD, and the script runs the checker on them.
        job = workflow_jobs(WORKFLOW)['install-windows']
        step = job[job.index('      - name: Install the signed archive and run it\n'):]
        self.assertIn('        shell: pwsh\n', step)
        self.assertIn('scripts/release/install-windows.ps1', step)
        for parameter in ('-Download $download', "-Checker (Join-Path $env:RUNNER_TEMP 'checker\\qa-release-install.exe')",
                          '-Version $env:VERSION', '-Commit $env:COMMIT', '-Work $work'):
            self.assertIn(parameter, step)
        for copied in ("candidate\\SHA256SUMS'", 'candidate\\rdy-$env:VERSION-x86_64-pc-windows-msvc.tar.gz',
                       "signature\\*'"):
            self.assertIn(copied, step)
        self.assertIn('if ($LASTEXITCODE -ne 0) { exit 1 }', step)
        # the checker run moved into the script: the step names no checker flag of its own
        for flag in ('--signer-line', '--download', 'kms_sshsig'):
            self.assertNotIn(flag, step)
        # its digest checks and its condition stay
        self.assertEqual(job.count('digest-mismatch: error'), 3)
        self.assertIn("    if: ${{ !cancelled() && needs.sign.result == 'success' }}\n", job)
        script = (ROOT / 'scripts/release/install-windows.ps1').read_text()
        for parameter in ('$Download', '$Checker', '$Version', '$Commit', '$Work'):
            self.assertIn(parameter, script)
        self.assertIn('kms_sshsig.ALLOWED_SIGNERS', script)
        for flag in ('--download $Download', '--signer-line $line', '--version $Version', '--commit $Commit',
                     '--target x86_64-pc-windows-msvc', "--unpack (Join-Path $Work 'unpack')",
                     '--prefix (Join-Path $Work "rdy-$Version")'):
            self.assertIn(flag, script)
        self.assertIn('if ($LASTEXITCODE -ne 0) { exit 1 }', script)
        # it copies nothing: the caller puts the files into DOWNLOAD
        for word in ('Copy-Item', 'Move-Item', 'Invoke-WebRequest', 'gh release'):
            self.assertNotIn(word, script)

    def test_rsig4_host_paths_refuse_the_candidate(self):
        flags = CANDIDATE.remap_flags(home='/Users/runner', cargo_home='/Users/runner/.cargo',
                                      rustup_home='/Users/runner/.rustup', source='/tmp/w/src', target_dir='/tmp/w/target')
        self.assertEqual(flags, ['--remap-path-prefix=/Users/runner=/build', '--remap-path-prefix=/home/runner=/build',
                                 '--remap-path-prefix=/Users/runner/.cargo=/cargo',
                                 '--remap-path-prefix=/Users/runner/.rustup=/rustup',
                                 '--remap-path-prefix=/tmp/w/src=/rdy', '--remap-path-prefix=/tmp/w/target=/target'])
        flags = CANDIDATE.remap_flags(home='/home/builder', cargo_home='/opt/cargo', rustup_home='/opt/rustup',
                                      source='/home/builder/w/src', target_dir='/home/builder/w/target')
        self.assertEqual(flags[:3], ['--remap-path-prefix=/Users/runner=/build', '--remap-path-prefix=/home/runner=/build',
                                     '--remap-path-prefix=/home/builder=/build'])
        with self.assertRaises(ControllerError) as caught:
            CANDIDATE.remap_flags(home='/home/a b', cargo_home='/c', rustup_home='/r', source='/s', target_dir='/t')
        self.assertEqual(str(caught.exception), 'a build path is not a plain absolute path')

        path = self.tmp / CANDIDATE.release_archive_name(V, LINUX)
        path.write_bytes(release_archive(LINUX, preview=False))
        self.assertEqual(CANDIDATE.inspect_archive(path, V, LINUX, extra=['/tmp/w']), 0)
        filler = b'\0' * (CANDIDATE.SCAN_CHUNK - 3)
        for binary in [b'panic at /home/runner/work/rdy-core/src/main.rs', b'/Users/runner/.cargo/registry/x',
                       b'/Users/dev/Repo/rdy', b'/home/ubuntu/.rustup/toolchains', filler + b'/home/runner/split',
                       b'built in /tmp/w/src/crates']:
            path.write_bytes(release_archive(LINUX, binary, preview=False))
            with self.assertRaises(ControllerError) as caught:
                CANDIDATE.inspect_archive(path, V, LINUX, extra=['/tmp/w'])
            self.assertEqual(str(caught.exception), 'the x86_64-unknown-linux-gnu binary holds 1 host path')
            self.assertNotIn('runner', str(caught.exception))
        path.write_bytes(release_archive(LINUX, b'/home/a and /Users/b', preview=False))
        with self.assertRaises(ControllerError) as caught:
            CANDIDATE.inspect_archive(path, V, LINUX, extra=[])
        self.assertEqual(str(caught.exception), 'the x86_64-unknown-linux-gnu binary holds 2 host paths')
        stem = 'rdy-' + V + '-' + LINUX
        for members in ([(stem + '/LICENSE-MIT', b'x', 'file')],
                        [(stem + '/rdy', b'a', 'file'), (stem + '/rdy', b'b', 'file')],
                        [(stem + '/rdy', '/etc/passwd', 'link')],
                        [(stem + '/rdy', b'a', 'file'), ('../escape', b'x', 'file')],
                        [('rdy-' + V + '-preview-' + LINUX + '/rdy', b'a', 'file')]):
            path.write_bytes(tar_gz(members))
            with self.assertRaises(ControllerError) as caught:
                CANDIDATE.inspect_archive(path, V, LINUX, extra=[])
            self.assertEqual(str(caught.exception), 'the x86_64-unknown-linux-gnu archive is not one packaged release')


class agi6_Candidate(Fixture):
    """`build` end to end, over a real Git commit and real executables: only cargo and the tools it
    would have built are stand-ins."""

    def source_commit(self, bundle, sidecar=None, table=True, sample=True):
        repo = self.tmp / 'repo'
        repo.mkdir()
        git(repo, 'init', '-q')
        (repo / 'release').mkdir()
        (repo / 'release/notes.md').write_text('# rdy\n')
        if sample:
            (repo / 'samples/tally').mkdir(parents=True)
            for name in ('tally.rdydump', 'freeze.json'):
                (repo / 'samples/tally' / name).write_bytes((ROOT / 'samples/tally' / name).read_bytes())
            git(repo, 'add', 'samples')
        if table:
            tool_table = repo / 'crates/rdy-engine/kungfu-tools.json'
            tool_table.parent.mkdir(parents=True)
            tool_table.write_bytes(guide_tests.TABLE.read_bytes())
            git(repo, 'add', 'crates')
        if bundle is not None:
            (repo / 'release/agent-guide.json').write_bytes(bundle)
            digest = sha(bundle).encode() + b'\n'
            (repo / 'release/agent-guide.sha256').write_bytes(digest if sidecar is None else sidecar)
        git(repo, 'add', 'release')
        return repo, commit_version(repo, V, 'source')

    def toolchain(self, built, packaged, target=LINUX):
        """A cargo that `builds` rdy (reply `built`) and tools that package rdy (reply `packaged`). For
        the Windows target the executables and tools are `.exe` files (scripts, on this host)."""
        exe = '.exe' if target == WINDOWS else ''
        tools = self.tmp / 'tools'
        tools.mkdir()
        version = ('if sys.argv[1:] == ["--version"]:\n'
                   '    print("rdy ' + V + '")\n'
                   '    sys.exit(0)\n')
        guide_tests.write_executable(tools / 'built-rdy', guide_tests.binary_source(built, version))
        guide_tests.write_executable(tools / 'packaged-rdy', guide_tests.binary_source(packaged, version))
        log = self.tmp / 'steps.log'
        guide_tests.write_executable(tools / ('qa-release-sources' + exe), (
            '#!/usr/bin/env python3\n'
            'import os, sys\n'
            'out = sys.argv[sys.argv.index("--out") + 1]\n'
            'os.mkdir(out)\n'
            'open(os.path.join(out, "imbl-7.0.2.crate"), "wb").write(b"crate")\n'))
        guide_tests.write_executable(tools / ('qa-release-package' + exe), (
            '#!/usr/bin/env python3\n'
            'import os, sys, tarfile\n'
            'value = lambda name: sys.argv[sys.argv.index(name) + 1]\n'
            'out, version, target = value("--out"), value("--version"), value("--target")\n'
            'os.mkdir(out)\n'
            'stem = "rdy-" + version + "-" + target\n'
            'path = os.path.join(out, stem + ".tar.gz")\n'
            'with tarfile.open(path, "w:gz") as archive:\n'
            '    archive.add(%r, arcname=stem + "/rdy%s")\n'
            'open(%r, "a").write("package\\n")\n'
            'print(path)\n' % (str(tools / 'packaged-rdy'), exe, str(log))))
        bin_dir = self.tmp / 'bin'
        bin_dir.mkdir()
        # each build call makes only the binaries it names (`--bin`), in the target it is given
        guide_tests.write_executable(bin_dir / 'cargo', (
            '#!/usr/bin/env python3\n'
            'import json, os, shutil, sys\n'
            'open(%r, "a").write(json.dumps(sys.argv[1:]) + "\\n")\n'
            'open(%r, "a").write(os.environ.get("CARGO_TARGET_DIR", "") + "\\n")\n'
            'if sys.argv[1] == "build":\n'
            '    release = os.path.join(os.environ["CARGO_TARGET_DIR"], "release")\n'
            '    os.makedirs(release, exist_ok=True)\n'
            '    names = [sys.argv[i + 1] for i, a in enumerate(sys.argv[:-1]) if a == "--bin"]\n'
            '    if "rdy" in names:\n'
            '        shutil.copy(%r, os.path.join(release, "rdy%s"))\n'
            '    for tool in ("qa-release-sources", "qa-release-package"):\n'
            '        if tool in names:\n'
            '            shutil.copy(os.path.join(%r, tool + "%s"), release)\n'
            % (str(self.tmp / 'cargo-calls.jsonl'), str(self.tmp / 'cargo-targets.txt'), str(tools / 'built-rdy'),
               exe, str(tools), exe)))
        if target == LINUX:
            self.fake_qemu(bin_dir)
        return bin_dir, log

    def fake_qemu(self, bin_dir):
        """A `qemu-x86_64` that logs its arguments and answers as the packaged rdy would: `--version` runs
        the extracted binary itself, and the no-daemon load, fsck and dump answer from the frozen record.
        `self.qemu_mode` picks a failure: signal, nonzero, sleep or version."""
        freeze = json.loads((ROOT / 'samples/tally/freeze.json').read_text())
        reply = {'dump_format': freeze['dump_format'], 'store_format': freeze['store_format'],
                 'landings': 1, 'tags': 1}
        guide_tests.write_executable(bin_dir / 'qemu-x86_64', (
            '#!/usr/bin/env python3\n'
            'import hashlib, json, os, resource, signal, sys, time\n'
            'resource.setrlimit(resource.RLIMIT_CORE, (0, 0))\n'
            'argv = sys.argv[1:]\n'
            'binary, args = argv[4], argv[5:]\n'
            'open(%r, "a").write(json.dumps({"argv": argv, "home": os.environ.get("HOME"),\n'
            '    "sysroot_env": os.environ.get("RELEASE_BASELINE_SYSROOT"),\n'
            '    "present": os.path.isfile(binary), "sha256": hashlib.sha256(open(binary, "rb").read()).hexdigest()}) + "\\n")\n'
            'mode = %r\n'
            'op = args[1] if args[:1] == ["--json"] else args[0]\n'
            'if mode == "signal" and op == "load":\n'
            # the same pid dies by SIGILL as /bin/sh, not as Python: on macOS a Python.app crash
            # opens a "Python quit unexpectedly" dialog on every run
            '    os.execv("/bin/sh", ["sh", "-c", "kill -ILL $$"])\n'
            'if mode == "nonzero" and op == "load":\n'
            '    sys.exit(4)\n'
            'if mode == "sleep" and op == "load":\n'
            '    time.sleep(30)\n'
            'if mode == "version" and op == "--version":\n'
            '    print("rdy 9.9.9")\n'
            '    sys.exit(0)\n'
            'if op == "--version":\n'
            '    os.execv(binary, [binary] + args)\n'
            'if op == "load":\n'
            '    print(json.dumps(%r))\n'
            'elif op == "fsck":\n'
            '    print("{}")\n'
            'elif op == "dump":\n'
            '    open(args[args.index("--out") + 1], "wb").write(b"dump")\n'
            '    print(json.dumps({"dump_format": %r}))\n'
            'else:\n'
            '    sys.exit(64)\n'
            % (str(self.tmp / 'qemu-calls.jsonl'), getattr(self, 'qemu_mode', 'ok'), reply, freeze['dump_format'])))

    def build(self, repo, commit, bin_dir, target=LINUX, path=None):
        home = self.tmp / 'build-home'
        home.mkdir(exist_ok=True)
        env = dict(os.environ, PATH=str(bin_dir) + os.pathsep + (os.environ['PATH'] if path is None else path),
                   CARGO_HOME=str(home / 'cargo'), RUSTUP_HOME=str(home / 'rustup'))
        env['USERPROFILE' if target == WINDOWS else 'HOME'] = str(home)
        if target == LINUX and getattr(self, 'sysroot', True):
            env['RELEASE_BASELINE_SYSROOT'] = str(self.baseline_sysroot())
        return CANDIDATE.build(repo, commit, V, target, self.tmp / 'work', self.tmp / 'out', BUILD_RUN_ID, ATTEMPT,
                               env=env)

    def test_relc1_windows_guide_example_path_is_not_a_host_path(self):
        # The agent guide (release/agent-guide.json, built into rdy.exe) names the example path
        # `C:\Users\ana\...` in prose and JSON-escaped. Candidate run 42692772403 at 36b8ad7b refused
        # the Windows build with "3 host paths" for exactly these three spellings.
        path = self.tmp / CANDIDATE.release_archive_name(V, WINDOWS)
        extra = ['C:\\Users\\runneradmin', 'D:\\a\\_temp\\rdy-candidate']
        guide = (b'A path on disk is native, such as `C:\\Users\\ana\\shop.rdydump` for a dump\'s `out`. '
                 b'In JSON, write each backslash twice: `"C:\\\\Users\\\\ana\\\\shop.rdydump"`.\n'
                 b'with a native path, such as `C:\\Users\\ana\\shop`. Messages show plain drive paths\n')
        filler = b'\0' * (CANDIDATE.SCAN_CHUNK - 20)
        for binary in (guide, 'C:\\Users\\ana\\shop`'.encode('utf-16-le'),
                       filler + b'`C:\\Users\\ana\\shop.rdydump`'):
            path.write_bytes(release_archive(WINDOWS, b'MZ rdy ' + binary, preview=False))
            self.assertEqual(CANDIDATE.inspect_archive(path, V, WINDOWS, extra=extra), 0, binary[-60:])
        # Every other user path still refuses, next to the example too, and so does the example
        # user's home with anything but a documented token.
        for binary in (guide + b'C:\\Users\\dev\\Repo', b'C:\\Users\\anabel\\x', b'C:\\Users\\Ana\\x',
                       b'\\Users\\ana\\x', guide + 'C:\\Users\\runneradmin\\.cargo'.encode('utf-16-le'),
                       b'C:\\Users\\ana\\..\\runneradmin\\x', b'C:\\Users\\ana\\.cargo\\registry\\src',
                       'C:\\Users\\ana\\.rustup\\toolchains'.encode('utf-16-le'), b'C:/Users/ana/src/main.rs',
                       b'C:/Users/ana/shop ', b'C:\\Users\\ana\\shop',
                       filler + b'C:\\Users\\ana\\shop\\src\\lib.rs'):
            path.write_bytes(release_archive(WINDOWS, b'MZ rdy ' + binary, preview=False))
            with self.assertRaises(ControllerError) as caught:
                CANDIDATE.inspect_archive(path, V, WINDOWS, extra=extra)
            self.assertEqual(str(caught.exception), 'the ' + WINDOWS + ' binary holds 1 host path', binary[-60:])
        # the example is no exception on a machine whose own home is the example's
        path.write_bytes(release_archive(WINDOWS, b'MZ rdy ' + guide, preview=False))
        with self.assertRaises(ControllerError) as caught:
            CANDIDATE.inspect_archive(path, V, WINDOWS, extra=['C:\\Users\\ana'])
        self.assertEqual(str(caught.exception), 'the ' + WINDOWS + ' binary holds 3 host paths')
        # a scan stopped at the hit cap read only part of the binary, so it drops no example
        path.write_bytes(release_archive(WINDOWS, b'MZ ' + b'`C:\\Users\\ana\\shop` ' * CANDIDATE.SCAN_HITS_MAX,
                                         preview=False))
        with self.assertRaises(ControllerError):
            CANDIDATE.inspect_archive(path, V, WINDOWS, extra=extra)
        # Linux and macOS have no example exception.
        path = self.tmp / CANDIDATE.release_archive_name(V, LINUX)
        path.write_bytes(release_archive(LINUX, b'/Users/ana/shop', preview=False))
        with self.assertRaises(ControllerError):
            CANDIDATE.inspect_archive(path, V, LINUX)

    # What rdy.exe holds of the guide's example path: the raw bundle bytes and the parsed row text,
    # each token with the characters that close it in the guide.
    EXAMPLE_TOKENS = (
        'C:\\Users\\ana\\shop`', 'C:\\Users\\ana\\shop.rdydump`', 'C:\\\\Users\\\\ana\\\\shop.rdydump"',
        'C:\\\\Users\\\\ana\\\\shop`', 'C:\\\\Users\\\\ana\\\\shop.rdydump`',
        'C:\\\\\\\\Users\\\\\\\\ana\\\\\\\\shop.rdydump\\"',
    )

    def scan_windows(self, text, encoding, extra=()):
        path = self.tmp / CANDIDATE.release_archive_name(V, WINDOWS)
        path.write_bytes(release_archive(WINDOWS, b'MZ rdy ' + text.encode(encoding), preview=False))
        return CANDIDATE.inspect_archive(path, V, WINDOWS, extra=list(extra))

    def test_relc1_each_documented_example_token_passes_the_windows_scan(self):
        for token in self.EXAMPLE_TOKENS:
            for encoding in ('utf-8', 'utf-16-le'):
                self.assertEqual(self.scan_windows('x ' + token + ' y', encoding), 0, (token, encoding))

    def test_relc1_only_the_exact_example_tokens_pass_the_windows_scan(self):
        for text in ('C:\\Users\\ana\\shop dir\\src\\lib.rs', '`C:\\Users\\ana\\shop dir`',
                     'C:\\Users\\ana\\shop\\src\\lib.rs', '`C:\\Users\\ana\\shop\\src\\lib.rs`',
                     'C:\\Users\\ana\\other', '`C:\\Users\\ana\\other`', 'C:\\Users\\ana\\shop\u00e9',
                     '`C:\\Users\\ana\\shop\u00e9`', '`C:\\Users\\ana\\shop\\x`'):
            for encoding in ('utf-8', 'utf-16-le'):
                with self.assertRaises(ControllerError, msg=(text, encoding)) as caught:
                    self.scan_windows(text, encoding)
                self.assertEqual(str(caught.exception), 'the ' + WINDOWS + ' binary holds 1 host path', (text, encoding))
        # a token followed by a path is flagged, in both encodings
        for token in self.EXAMPLE_TOKENS:
            for encoding in ('utf-8', 'utf-16-le'):
                with self.assertRaises(ControllerError, msg=(token, encoding)):
                    self.scan_windows(token[:-1] + '\\x', encoding)

    def test_relc1_builder_home_at_the_example_home_removes_the_example_exemption(self):
        for token in self.EXAMPLE_TOKENS:
            for encoding in ('utf-8', 'utf-16-le'):
                with self.assertRaises(ControllerError, msg=(token, encoding)):
                    self.scan_windows(token, encoding, extra=['C:\\Users\\ana'])
                with self.assertRaises(ControllerError, msg=(token, encoding)):
                    self.scan_windows(token, encoding, extra=['C:/Users/ana/work'])

    def test_relc1_example_tokens_match_the_constant_and_occur_in_the_guide(self):
        self.assertEqual(sorted(CANDIDATE.WINDOWS_EXAMPLE_TOKENS), sorted(self.EXAMPLE_TOKENS))
        root = Path(__file__).resolve().parents[2]
        raw = (root / 'release' / 'agent-guide.json').read_text(encoding='utf-8')
        rows = '\n'.join(row['text'] for ruleset in json.loads(raw)['rulesets'] for row in ruleset['rows'])
        for token in self.EXAMPLE_TOKENS:
            self.assertTrue(token in raw or token in rows, token)
        # and the guide holds no other text under the example home
        for text in (raw, rows):
            spans = [m.span() for token in self.EXAMPLE_TOKENS
                     for m in re.finditer(re.escape(token), text)]
            for m in re.finditer(r'(?i)Users[\\/]+ana', text):
                self.assertTrue(any(a <= m.start() and m.end() <= b for a, b in spans), text[m.start() - 5:m.end() + 20])

    def test_relc1_native_windows_build_uses_exe_and_remaps_paths(self):
        raw = guide_tests.valid_bundle(V)
        reply = guide_tests.reply_of(json.loads(raw))
        repo, commit = self.source_commit(raw)
        bin_dir, log = self.toolchain(reply, reply, WINDOWS)
        # This host's paths are POSIX paths; the Windows runner's are Windows paths, which the
        # remap check admits by their drive. Here the check admits this host's paths as well.
        flags = []
        real = CANDIDATE.remap_flags

        def remember(*args, **kw):
            self.assertTrue(kw['windows'], 'a Windows build remaps Windows paths')
            flags.append(args)
            return real(*args, **kw)
        import unittest.mock as mock
        with mock.patch.object(CANDIDATE, 'WINDOWS_PATH_RE', re.compile(r'(?:[A-Za-z]:[\\/]|/)[^\s=\x00-\x1f]+')), \
                mock.patch.object(CANDIDATE, 'remap_flags', remember):
            receipt = self.build(repo, commit, bin_dir, WINDOWS)
        name = CANDIDATE.release_archive_name(V, WINDOWS)
        self.assertEqual(name, 'rdy-' + V + '-x86_64-pc-windows-msvc.tar.gz')
        self.assertEqual(log.read_text(), 'package\n')
        self.assertEqual(receipt['archive']['name'], name)
        self.assertEqual(sorted(p.name for p in (self.tmp / 'out').iterdir()), sorted([name, 'build-' + WINDOWS + '.json']))
        with tarfile.open(str(self.tmp / 'out' / name)) as archive:
            self.assertEqual(archive.getnames(), ['rdy-' + V + '-' + WINDOWS + '/rdy.exe'])
        # the home is the profile of this Windows build, and the cargo and rustup homes are the build's own
        home = str(self.tmp / 'build-home')
        self.assertEqual(flags[0][0], home)
        self.assertEqual(flags[0][1:3], (home + '/cargo', home + '/rustup'))
        # a host path in the packaged executable refuses the candidate, in UTF-8 and in UTF-16
        shutil.rmtree(str(self.tmp / 'out'))
        shutil.rmtree(str(self.tmp / 'work'))
        for leak in (b'C:\\Users\\runner\\x', 'C:\\Users\\runner\\x'.encode('utf-16-le')):
            marked = guide_tests.reply_of(json.loads(raw))
            for stale in ('tools', 'bin'):
                shutil.rmtree(str(self.tmp / stale), True)
            (self.tmp / 'steps.log').unlink()
            with mock.patch.object(CANDIDATE, 'WINDOWS_PATH_RE', re.compile(r'(?:[A-Za-z]:[\\/]|/)[^\s=\x00-\x1f]+')), \
                    mock.patch.object(CANDIDATE, 'check_packaged_guide', lambda *a, **k: None):
                bin_dir, log = self.toolchain(reply, marked, WINDOWS)
                packaged = self.tmp / 'tools' / 'packaged-rdy'
                packaged.write_bytes(packaged.read_bytes() + b'\n# ' + leak)
                with self.assertRaises(ControllerError) as caught:
                    self.build(repo, commit, bin_dir, WINDOWS)
            self.assertEqual(str(caught.exception), 'the ' + WINDOWS + ' binary holds 1 host path')
            shutil.rmtree(str(self.tmp / 'work'), True)
            shutil.rmtree(str(self.tmp / 'out'), True)

    def refused(self, repo, commit, bin_dir, text):
        with self.assertRaises(ControllerError) as caught:
            self.build(repo, commit, bin_dir)
        self.assertEqual(str(caught.exception), text)
        self.assertFalse((self.tmp / 'out').exists(), 'a failed comparison leaves no archive and no receipt')

    def test_agi6_candidate_checks_guide_before_receipt(self):
        raw = guide_tests.valid_bundle(V)
        reply = guide_tests.reply_of(json.loads(raw))
        # What counts is the packaged binary, not the build's own copy or the source files.
        locked = json.loads(json.dumps(reply))
        locked['instructions'][1]['locked'] = False
        repo, commit = self.source_commit(raw)
        bin_dir, log = self.toolchain(reply, locked)
        self.refused(repo, commit, bin_dir, guide_tests.Agi6Binary.DIFFERS[:-1])
        self.assertEqual(log.read_text(), 'package\n', 'the check follows packaging')
        for entry in self.tmp.iterdir():
            shutil.rmtree(entry) if entry.is_dir() else entry.unlink()
        repo, commit = self.source_commit(raw)
        bin_dir, log = self.toolchain(reply, reply)
        receipt = self.build(repo, commit, bin_dir)
        # The guide of S passed, then the receipt names S and the checked archive by its digest.
        self.assertEqual(log.read_text(), 'package\n')
        name = CANDIDATE.release_archive_name(V, LINUX)
        self.assertEqual(receipt['commit'], commit)
        self.assertEqual(git(repo, 'show', commit + ':release/agent-guide.sha256'), sha(raw))
        self.assertEqual(receipt['archive']['sha256'], sha((self.tmp / 'out' / name).read_bytes()))
        self.assertEqual(sorted(p.name for p in (self.tmp / 'out').iterdir()), sorted([name, 'build-' + LINUX + '.json']))

    # R5904: the packaged Linux bytes run on baseline x86-64 before any receipt.
    MASK = 'qemu64,-sse3,-cx16,-lahf-lm'

    def fresh(self, mode='ok', sample=True):
        """A new source commit and toolchain, after any earlier build of the test."""
        for entry in self.tmp.iterdir():
            shutil.rmtree(entry) if entry.is_dir() else entry.unlink()
        self.qemu_mode = mode
        raw = guide_tests.valid_bundle(V)
        reply = guide_tests.reply_of(json.loads(raw))
        repo, commit = self.source_commit(raw, sample=sample)
        bin_dir, log = self.toolchain(reply, reply)
        return repo, commit, bin_dir

    def baseline_sysroot(self):
        """A stand-in for the plain amd64 sysroot the workflow extracts: only its loader is checked."""
        root = self.tmp / 'baseline-root'
        (root / 'lib64').mkdir(parents=True, exist_ok=True)
        (root / 'lib64' / 'ld-linux-x86-64.so.2').write_bytes(b'loader')
        return root

    def qemu_calls(self):
        path = self.tmp / 'qemu-calls.jsonl'
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def test_r5904_baseline_check_runs_packaged_bytes(self):
        repo, commit, bin_dir = self.fresh()
        events = []
        real_receipt = CANDIDATE.build_receipt
        real_rmtree = shutil.rmtree
        work = self.tmp / 'work'

        def receipt(*args, **kw):
            events.append(('receipt', len(self.qemu_calls()), (work / 'guide-check').exists()))
            return real_receipt(*args, **kw)

        def rmtree(path, *args, **kw):
            if Path(path) == work / 'guide-check':
                events.append(('cleanup', len(self.qemu_calls())))
            return real_rmtree(path, *args, **kw)
        import unittest.mock as mock
        with mock.patch.object(CANDIDATE, 'build_receipt', receipt), \
                mock.patch.object(CANDIDATE.shutil, 'rmtree', rmtree):
            self.build(repo, commit, bin_dir)
        calls = self.qemu_calls()
        binary = str(work / 'guide-check' / 'rdy')
        prefix = ['-L', str(self.tmp / 'baseline-root'), '-cpu', self.MASK, binary]
        self.assertEqual([c['argv'][:5] for c in calls], [prefix] * 4)
        dump_copy, project, out_dump = calls[1]['argv'][8], calls[1]['argv'][9], calls[3]['argv'][-1]
        # the sysroot reaches qemu as -L, never the rdy child's environment
        self.assertEqual({c['sysroot_env'] for c in calls}, {None})
        self.assertEqual([c['argv'][5:] for c in calls], [
            ['--version'],
            ['--json', 'load', '--no-daemon', dump_copy, project],
            ['--json', 'fsck', '--no-daemon', '--project', project],
            ['--json', 'dump', '--no-daemon', '--project', project, '--out', out_dump]])
        # the bytes run are the packaged archive's, the sample is the one of the source archive
        packaged = (self.tmp / 'tools' / 'packaged-rdy').read_bytes()
        self.assertEqual({c['sha256'] for c in calls}, {sha(packaged)})
        self.assertTrue(all(c['present'] for c in calls))
        self.assertEqual(Path(dump_copy).name, 'tally.rdydump')
        # an isolated person, not the builder's home
        self.assertNotIn(str(self.tmp / 'build-home'), {c['home'] for c in calls})
        self.assertTrue(all(str(work) in c['home'] for c in calls))
        # both checks, then cleanup of the extracted binary, then the receipt
        self.assertEqual(events, [('cleanup', 4), ('receipt', 4, False)])
        self.assertFalse((work / 'guide-check').exists())

    def test_r5904_baseline_check_runs_only_for_linux(self):
        repo, commit, bin_dir = self.fresh()
        (bin_dir / 'qemu-x86_64').unlink()
        raw = guide_tests.valid_bundle(V)
        import unittest.mock as mock
        with mock.patch.object(CANDIDATE, 'check_packaged_guide', lambda *a, **k: None), \
                mock.patch.object(CANDIDATE, 'check_baseline_cpu') as baseline:
            self.build(repo, commit, bin_dir, MAC)
        baseline.assert_not_called()

    def test_r5904_sigill_and_missing_emulator_refuse_receipt(self):
        text = 'the packaged Linux binary failed the baseline x86-64 check'
        import unittest.mock as mock
        cases = [('signal', text), ('nonzero', text), ('version', text), ('sleep', text),
                 ('missing sample', 'the baseline x86-64 check needs the frozen sample dump'),
                 ('missing emulator', 'baseline x86-64 check needs qemu-x86_64'),
                 ('missing sysroot', 'the baseline x86-64 check needs the baseline sysroot')]
        for mode, reason in cases:
            with self.subTest(mode=mode):
                self.sysroot = mode != 'missing sysroot'
                repo, commit, bin_dir = self.fresh(mode if mode in ('signal', 'nonzero', 'version', 'sleep')
                                                         else 'ok', sample=mode != 'missing sample')
                path = None
                if mode == 'missing emulator':
                    (bin_dir / 'qemu-x86_64').unlink()
                    python = self.tmp / 'python-only'
                    python.mkdir()
                    (python / 'python3').symlink_to(sys.executable)
                    path = str(python)
                with mock.patch.object(CANDIDATE, 'HELPER_DEADLINE', 2 if mode == 'sleep' else CANDIDATE.HELPER_DEADLINE):
                    with self.assertRaises(ControllerError) as caught:
                        self.build(repo, commit, bin_dir, path=path)
                self.assertEqual(str(caught.exception), reason)
                self.assertFalse((self.tmp / 'out').exists(), 'no receipt and no candidate archive')
                self.assertFalse((self.tmp / 'work' / 'guide-check').exists(), 'cleanup runs on failure too')

    def test_relc2_the_build_compiles_rdy_and_the_two_release_tools_only(self):
        # rdy-qa has ten binaries; the candidate build runs two of them, so it builds only those.
        raw = guide_tests.valid_bundle(V)
        reply = guide_tests.reply_of(json.loads(raw))
        repo, commit = self.source_commit(raw)
        bin_dir, _ = self.toolchain(reply, reply)
        self.build(repo, commit, bin_dir)
        calls = [json.loads(line) for line in (self.tmp / 'cargo-calls.jsonl').read_text().splitlines()]
        self.assertEqual(calls, [['fetch', '--locked']] + REDUCED_BUILD)

    def test_r6803_candidate_builds_reduced_tools(self):
        # rdy alone, then the two release tools without rdy-qa's `qa` feature, in the one target
        raw = guide_tests.valid_bundle(V)
        reply = guide_tests.reply_of(json.loads(raw))
        repo, commit = self.source_commit(raw)
        bin_dir, log = self.toolchain(reply, reply)
        self.build(repo, commit, bin_dir)
        calls = [json.loads(line) for line in (self.tmp / 'cargo-calls.jsonl').read_text().splitlines()]
        self.assertEqual(calls, [['fetch', '--locked']] + REDUCED_BUILD)
        for call in calls[1:]:
            self.assertNotIn('--bins', call)
            self.assertNotIn('--all-features', call)
            self.assertNotIn('--features', call)
        targets = (self.tmp / 'cargo-targets.txt').read_text().splitlines()
        self.assertEqual(targets, [str(self.tmp / 'work' / 'target')] * 3)
        # both tools ran: the sources were staged and the archive packaged from the reduced build
        self.assertEqual(log.read_text(), 'package\n')
        self.assertEqual((self.tmp / 'work' / 'sources' / 'imbl-7.0.2.crate').read_bytes(), b'crate')

        # The normal graph of that build: the manifest's features, dependencies and binaries, and
        # the library's modules.
        self.assertIsNotNone(tomllib, TOML_MISSING)
        manifest = tomllib.loads((ROOT / 'crates/rdy-qa/Cargo.toml').read_text())
        features = manifest['features']
        self.assertEqual(features['default'], ['qa'])
        self.assertEqual(sorted(features['qa']), sorted('dep:' + name for name in QA_ONLY_DEPENDENCIES))
        dependencies = manifest['dependencies']
        normal = sorted(name for name, spec in dependencies.items()
                        if not (isinstance(spec, dict) and spec.get('optional')))
        self.assertEqual(normal, REDUCED_NORMAL_DEPENDENCIES)
        optional = sorted(name for name, spec in dependencies.items()
                          if isinstance(spec, dict) and spec.get('optional'))
        self.assertEqual(optional, sorted(QA_ONLY_DEPENDENCIES + GATE_GRAPH_PINS))
        windows = manifest['target']["cfg(windows)"]['dependencies']
        self.assertEqual(sorted(windows), ['windows-sys'])
        self.assertFalse(windows['windows-sys'].get('optional', False))
        # rdy-cli alone resolves the windows-sys that `platform` needs: the workspace entry carries
        # its groups, so the second call compiles no engine, daemon or tokio unit again on Windows.
        # Win32_System_Memory is on in rdy-cli's own graph (schannel, stacker).
        workspace = tomllib.loads((ROOT / 'Cargo.toml').read_text())
        shared = set(workspace['workspace']['dependencies']['windows-sys']['features'])
        for group in ('Win32_Security_Authorization', 'Win32_NetworkManagement_IpHelper',
                      'Win32_System_Diagnostics_ToolHelp', 'Win32_System_JobObjects'):
            self.assertIn(group, shared)
        self.assertTrue(windows['windows-sys']['workspace'])
        self.assertEqual(sorted(set(windows['windows-sys'].get('features', [])) - shared), ['Win32_System_Memory'])
        # no other feature turns `qa` or a QA-only dependency back on
        for name, enabled in features.items():
            if name in ('default', 'qa'):
                continue
            for entry in enabled:
                self.assertNotEqual(entry, 'qa', name)
                dependency = entry.split('/')[0].removeprefix('dep:')
                if dependency in QA_ONLY_DEPENDENCIES:
                    self.assertTrue(entry.startswith(dependency + '?/'), (name, entry))
        self.assertEqual(manifest['dev-dependencies']['rdy-qa'], {'path': '.', 'features': ['gate-graph']})
        bins = {entry['name']: entry for entry in manifest['bin']}
        tools = sorted(path.stem for path in (ROOT / 'crates/rdy-qa/src/bin').glob('*.rs'))
        self.assertEqual(sorted(bins), sorted(set(tools) - set(RELEASE_TOOLS)))
        for name, entry in bins.items():
            self.assertEqual(entry, {'name': name, 'path': 'src/bin/' + name + '.rs', 'required-features': ['qa']})
        library = (ROOT / 'crates/rdy-qa/src/lib.rs').read_text()
        modules = re.findall(r'^((?:#\[cfg\(feature = "qa"\)\]\n)?)pub mod (\w+);$', library, re.M)
        # every module of the library is a plain `pub mod`, `qa`-gated or not
        self.assertEqual(len(modules), len(re.findall(r'\bmod \w+', library)))
        self.assertEqual(sorted(name for gate, name in modules if not gate), REDUCED_MODULES)
        self.assertGreater(len(modules), len(REDUCED_MODULES))

    def test_r69010_reduced_tools_manifest_runs_with_python39_parser(self):
        # Both import branches: tomllib first and tomli only without it; neither one: no parser, which the
        # manifest checks report as a failure with the prerequisite, not a skip.
        seen = []

        def importer(*available):
            def import_module(name):
                seen.append(name)
                if name not in available:
                    raise ImportError(name)
                return 'module:' + name
            return import_module

        self.assertEqual(toml_parser(importer('tomllib', 'tomli')), 'module:tomllib')
        self.assertEqual(seen, ['tomllib'])  # tomli is never imported where tomllib exists
        seen.clear()
        self.assertEqual(toml_parser(importer('tomli')), 'module:tomli')
        self.assertEqual(seen, ['tomllib', 'tomli'])
        seen.clear()
        self.assertIsNone(toml_parser(importer()))
        self.assertEqual(seen, ['tomllib', 'tomli'])
        self.assertIn('tomli', TOML_MISSING)
        self.assertIn('tests/ci/requirements-release-producers.txt', TOML_MISSING)
        # this run has a parser, and on Python 3.9 and 3.10 it is the pinned tomli
        self.assertIsNotNone(tomllib, TOML_MISSING)
        if sys.version_info < (3, 11):
            self.assertEqual(tomllib.__name__, 'tomli')
        # the reduced-tools contract is never skipped, and the parser reads what its assertions read
        method = type(self).test_r6803_candidate_builds_reduced_tools
        self.assertFalse(getattr(method, '__unittest_skip__', False))
        manifest = tomllib.loads((ROOT / 'crates/rdy-qa/Cargo.toml').read_text())
        self.assertEqual(manifest['features']['default'], ['qa'])
        self.assertEqual(sorted(name for name, spec in manifest['dependencies'].items()
                                if not (isinstance(spec, dict) and spec.get('optional'))),
                         REDUCED_NORMAL_DEPENDENCIES)
        self.assertEqual(tomllib.loads((ROOT / 'Cargo.toml').read_text())['profile']['gate']['inherits'], 'release')
        # the pinned requirement installs it only where tomllib is missing
        requirements = (ROOT / 'tests/ci/requirements-release-producers.txt').read_text()
        self.assertEqual(re.findall(r'(?m)^tomli==.*?(?= \\$)', requirements),
                         ['tomli==2.2.1 ; python_version < "3.11"'])

    def test_fac1582_artifact_zip_does_not_depend_on_the_clock(self):
        # A test that builds its inputs twice wants equal records, so equal members must give an equal zip.
        import unittest.mock as mock
        members = [('archive.tar.gz', b'archive'), ('build.json', b'{}\n')]
        built = []
        with mock.patch.dict(os.environ):
            os.environ.pop('SOURCE_DATE_EPOCH', None)  # Python can take the member time from it, not the clock
            for number, now in enumerate((1800000000.0, 1800000004.0)):
                path = self.tmp / ('clock-%d.zip' % number)
                with mock.patch('time.time', return_value=now):
                    digest = artifact_zip(path, members)
                built.append((digest, path.read_bytes()))
        self.assertEqual(built[0], built[1])

    # R690G: every selected native candidate starts clean at S. No compiled output, fingerprint, build-script
    # output or compiler cache from anywhere but the job's own new target enters the signed archive's build.
    CACHE_ENV = ('RUSTC_WRAPPER', 'RUSTC_WORKSPACE_WRAPPER', 'CARGO_BUILD_RUSTC_WRAPPER',
                 'CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER', 'CARGO_BUILD_TARGET_DIR', 'SCCACHE_DIR', 'RUSTFLAGS')
    DEMO = ('crates/demo/src/lib.rs', 'crates/demo/build.rs', 'release/agent-guide.json')

    def observing_cargo(self, bin_dir):
        """The toolchain's cargo, which also records what each call saw before it ran: its directory, its
        target and that target's entries (None: no target yet), the build-cache environment, the encoded
        flags and the source it would compile (the bytes and modification time of each DEMO file)."""
        stub = bin_dir / 'cargo'
        body = stub.read_text().split('\n', 1)[1]
        guide_tests.write_executable(stub, (
            '#!/usr/bin/env python3\n'
            'import hashlib, json, os\n'
            'target = os.environ.get("CARGO_TARGET_DIR", "")\n'
            'source = {}\n'
            'for name in %r:\n'
            '    path = os.path.join(os.getcwd(), name)\n'
            '    if os.path.isfile(path):\n'
            '        source[name] = [hashlib.sha256(open(path, "rb").read()).hexdigest(), int(os.stat(path).st_mtime)]\n'
            'open(%r, "a").write(json.dumps({\n'
            '    "cwd": os.getcwd(), "target": target,\n'
            '    "entries": sorted(os.listdir(target)) if os.path.isdir(target) else None,\n'
            '    "env": {name: os.environ.get(name) for name in %r},\n'
            '    "incremental": os.environ.get("CARGO_INCREMENTAL"), "offline": os.environ.get("CARGO_NET_OFFLINE"),\n'
            '    "flags": os.environ.get("CARGO_ENCODED_RUSTFLAGS", "").split("\\x1f"), "source": source}) + "\\n")\n'
            % (self.DEMO, str(self.tmp / 'cargo-seen.jsonl'), self.CACHE_ENV)) + body)

    def seen(self):
        path = self.tmp / 'cargo-seen.jsonl'
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def clean_build(self, repo, commit, bin_dir):
        """`build` as the hosted runner calls it, in an environment with no compiler cache or wrapper. The
        release gate runs these controls offline (CARGO_NET_OFFLINE=true); a hosted candidate job is not,
        and `build` itself goes offline only after the locked fetch, so the fixture drops the parent's
        setting."""
        home = self.tmp / 'build-home'
        home.mkdir(exist_ok=True)
        env = {k: v for k, v in os.environ.items()
               if k not in self.CACHE_ENV and k != 'CARGO_NET_OFFLINE' and not k.startswith('SCCACHE_')}
        env.update(PATH=str(bin_dir) + os.pathsep + os.environ['PATH'], HOME=str(home),
                   CARGO_HOME=str(home / 'cargo'), RUSTUP_HOME=str(home / 'rustup'),
                   RELEASE_BASELINE_SYSROOT=str(self.baseline_sysroot()))
        return CANDIDATE.build(repo, commit, V, LINUX, self.tmp / 'work', self.tmp / 'out', BUILD_RUN_ID, ATTEMPT,
                               env=env)

    def demo_commit(self, repo, lib, script, when, bundle=None):
        """A commit of `repo` with the demo crate's source and build script, committed (and so archived) at
        `when`; with `bundle`, a new agent guide and its sidecar too."""
        (repo / 'crates/demo/src').mkdir(parents=True, exist_ok=True)
        (repo / 'crates/demo/src/lib.rs').write_bytes(lib)
        (repo / 'crates/demo/build.rs').write_bytes(script)
        if bundle is not None:
            (repo / 'release/agent-guide.json').write_bytes(bundle)
            (repo / 'release/agent-guide.sha256').write_bytes(sha(bundle).encode() + b'\n')
        git(repo, 'add', '-A')
        env = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1', GIT_AUTHOR_NAME='t',
                   GIT_AUTHOR_EMAIL='t@example.invalid', GIT_COMMITTER_NAME='t',
                   GIT_COMMITTER_EMAIL='t@example.invalid', GIT_AUTHOR_DATE=when, GIT_COMMITTER_DATE=when)
        subprocess.run(['git', '-C', str(repo), 'commit', '-q', '-m', 'demo at ' + when], check=True, env=env,
                       stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        return git(repo, 'rev-parse', 'HEAD')

    def test_r690g_candidate_starts_without_compiled_outputs(self):
        raw = guide_tests.valid_bundle(V)
        reply = guide_tests.reply_of(json.loads(raw))
        repo, commit = self.source_commit(raw)
        bin_dir, log = self.toolchain(reply, reply)
        self.observing_cargo(bin_dir)
        work, out = self.tmp / 'work', self.tmp / 'out'

        def refused(reason):
            with self.assertRaises(ControllerError) as caught:
                self.clean_build(repo, commit, bin_dir)
            self.assertEqual(str(caught.exception), reason)
            self.assertEqual(self.seen(), [], 'a refused build runs no cargo')

        # a work folder that holds a target (a restored or earlier build) is refused before any step, untouched
        stale = work / 'target' / 'release'
        stale.mkdir(parents=True)
        (stale / 'rdy').write_bytes(b'an earlier build')
        refused('the output directory already exists')
        self.assertEqual((stale / 'rdy').read_bytes(), b'an earlier build')
        self.assertFalse(out.exists())
        shutil.rmtree(str(work))
        # so is an output folder that already exists
        out.mkdir()
        refused('the output directory already exists')
        self.assertFalse(work.exists())
        out.rmdir()

        receipt = self.clean_build(repo, commit, bin_dir)
        seen = self.seen()
        calls = [json.loads(line) for line in (self.tmp / 'cargo-calls.jsonl').read_text().splitlines()]
        # the same locked commands and release profile as before: no new step, flag, profile or feature
        self.assertEqual(calls, [['fetch', '--locked']] + REDUCED_BUILD)
        self.assertEqual(len(seen), 3)
        source, target = str(work / 'src'), str(work / 'target')
        home = str(self.tmp / 'build-home')
        flags = CANDIDATE.remap_flags(home, home + '/cargo', home + '/rustup', source, target)
        for n, call in enumerate(seen):
            with self.subTest(call=calls[n]):
                # every call builds the fresh `git archive S` in the job's own new target (the working
                # directory as the OS reports it, with symlinks in the temporary root resolved)
                self.assertEqual((call['cwd'], call['target']), (os.path.realpath(source), target))
                self.assertEqual(call['env'], dict.fromkeys(self.CACHE_ENV))
                self.assertEqual(call['flags'], flags)
                self.assertEqual(call['incremental'], '0')
                self.assertEqual(call['offline'], None if n == 0 else 'true')
        # the target did not exist before the locked fetch: nothing was restored into it
        self.assertIsNone(seen[0]['entries'])
        # the second call reuses only what the first made inside this job
        self.assertEqual(seen[2]['entries'], ['release'])
        self.assertEqual(receipt['commit'], commit)
        self.assertEqual(log.read_text(), 'package\n')

        # The candidate path has no compiled-output restore or compiler cache: no cache action, wrapper or
        # outside target in the workflow, and no wrapper or target directory in the Cargo config of S.
        jobs = build_jobs()
        for word in ('actions/cache', 'sccache', 'RUSTC_WRAPPER', 'rustc-wrapper', 'CARGO_TARGET_DIR',
                     'CARGO_BUILD_TARGET_DIR', 'target-dir', 'restore-keys'):
            self.assertNotIn(word, WORKFLOW, word)
            self.assertNotIn(word, BUILD_WORKFLOW.read_text(), word)
        for name in ('build-mac', 'build-linux', 'build-windows'):
            with self.subTest(job=name):
                job = jobs[name]
                # no download at all: no build output and nothing of another run
                self.assertEqual(job.count('download-artifact@'), 0)
                self.assertEqual(job.count('candidate.py build '), 1)
                self.assertIn('--work "' if name != 'build-windows' else '--work "$env:', job)
                for word in ('--profile gate', '--release', 'cargo build', 'cargo test', 'cargo qa', 'gate-target'):
                    self.assertNotIn(word, job, word)
        self.assertIsNotNone(tomllib, TOML_MISSING)
        config = tomllib.loads((ROOT / '.cargo/config.toml').read_text())
        self.assertNotIn('build', config)
        self.assertNotIn('release', tomllib.loads((ROOT / 'Cargo.toml').read_text()).get('profile', {}))

    def test_r690g_clean_candidate_uses_current_source(self):
        root = self.tmp
        # build A, in its own work folder
        self.tmp = root / 'a'
        self.tmp.mkdir()
        raw_a = guide_tests.valid_bundle(V)
        reply_a = guide_tests.reply_of(json.loads(raw_a))
        repo, _ = self.source_commit(raw_a)
        lib_a, script_a = b'pub const X: u8 = 1;\n', b'fn main() {}\n'
        commit_a = self.demo_commit(repo, lib_a, script_a, '2026-06-01T12:00:00Z')
        bin_dir, _ = self.toolchain(reply_a, reply_a)
        self.observing_cargo(bin_dir)
        receipt_a = self.clean_build(repo, commit_a, bin_dir)
        seen_a = self.seen()
        self.assertEqual(seen_a[1]['source']['crates/demo/src/lib.rs'][0], sha(lib_a))
        self.assertTrue((self.tmp / 'work' / 'target' / 'release' / 'rdy').is_file())
        work_a = str(self.tmp / 'work')

        # S moves on: a same-length Rust change, a changed build script and guide, and a commit time older
        # than A's, so every archived file of S is older than A's outputs
        lib_s, script_s = b'pub const X: u8 = 2;\n', b'fn main() { println!("cargo::rerun-if-changed=build.rs"); }\n'
        self.assertEqual(len(lib_s), len(lib_a))
        value = json.loads(raw_a)
        value['rulesets'][-1]['rows'][0]['text'] += 'Changed at S.\n'
        raw_s = json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(',', ':')).encode() + b'\n'
        self.assertNotEqual(guide_tests.reply_of(value), reply_a)
        older = '2001-01-01T00:00:00Z'
        commit_s = self.demo_commit(repo, lib_s, script_s, older, raw_s)

        # a binary that still answers A's guide (an output kept from A) never gets a receipt at S
        self.tmp = root / 'stale'
        self.tmp.mkdir()
        bin_dir, _ = self.toolchain(reply_a, reply_a)
        with self.assertRaises(ControllerError) as caught:
            self.clean_build(repo, commit_s, bin_dir)
        self.assertEqual(str(caught.exception), guide_tests.Agi6Binary.DIFFERS[:-1])
        self.assertFalse((self.tmp / 'out').exists())

        # the build at S, at a relocated path: a new target, S's bytes and S's paths only
        self.tmp = root / 's'
        self.tmp.mkdir()
        reply_s = guide_tests.reply_of(json.loads(raw_s))
        bin_dir, _ = self.toolchain(reply_s, reply_s)
        self.observing_cargo(bin_dir)
        receipt_s = self.clean_build(repo, commit_s, bin_dir)
        seen_s = self.seen()
        self.assertIsNone(seen_s[0]['entries'])
        when = int(subprocess.run(['git', '-C', str(repo), 'show', '-s', '--format=%ct', commit_s], check=True,
                                  stdout=subprocess.PIPE).stdout.decode())
        for call in seen_s:
            self.assertEqual(call['cwd'], os.path.realpath(str(self.tmp / 'work' / 'src')))
            self.assertEqual(call['target'], str(self.tmp / 'work' / 'target'))
            self.assertEqual(call['source'], {'crates/demo/src/lib.rs': [sha(lib_s), when],
                                              'crates/demo/build.rs': [sha(script_s), when],
                                              'release/agent-guide.json': [sha(raw_s), when]})
            # no path of A's build reaches S's flags or calls
            self.assertFalse(any(work_a in flag for flag in call['flags']), call['flags'])
            self.assertNotIn(work_a, call['cwd'] + call['target'])
            self.assertNotIn(os.path.realpath(work_a), call['cwd'] + call['target'])
        self.assertLess(when, int(seen_a[1]['source']['crates/demo/src/lib.rs'][1]))
        self.assertEqual(receipt_s['commit'], commit_s)
        self.assertNotEqual(receipt_s['commit'], receipt_a['commit'])
        # A's outputs are still there, and S's build is refused in A's folder rather than reusing them
        self.assertTrue(Path(work_a, 'target', 'release', 'rdy').is_file())
        with self.assertRaises(ControllerError) as caught:
            CANDIDATE.build(repo, commit_s, V, LINUX, Path(work_a), self.tmp / 'out-again', BUILD_RUN_ID, ATTEMPT,
                            env=dict(os.environ, PATH=str(bin_dir) + os.pathsep + os.environ['PATH']))
        self.assertEqual(str(caught.exception), 'the output directory already exists')

    def test_agi6_the_guide_at_the_commit_must_stand_on_its_own(self):
        raw = guide_tests.valid_bundle(V)
        reply = guide_tests.reply_of(json.loads(raw))
        repo, commit = self.source_commit(raw, b'0' * 64 + b'\n')
        bin_dir, _ = self.toolchain(reply, reply)
        self.refused(repo, commit, bin_dir, 'embedded guide: release/agent-guide.json does not match '
                     'release/agent-guide.sha256; ' + guide_tests.FIX)

    def test_agi6_a_commit_with_no_guide_issues_no_receipt(self):
        raw = guide_tests.valid_bundle(V)
        reply = guide_tests.reply_of(json.loads(raw))
        repo, commit = self.source_commit(None)
        bin_dir, _ = self.toolchain(reply, reply)
        self.refused(repo, commit, bin_dir,
                     'embedded guide: missing release/agent-guide.json; ' + guide_tests.FIX)

    def test_kfu1_a_commit_with_no_table_issues_no_receipt(self):
        raw = guide_tests.valid_bundle(V)
        reply = guide_tests.reply_of(json.loads(raw))
        repo, commit = self.source_commit(raw, table=False)
        bin_dir, _ = self.toolchain(reply, reply)
        self.refused(repo, commit, bin_dir, 'kungfu catalogue: invalid table')

    def test_kfu1_the_table_comes_from_the_commit(self):
        # The candidate reads the table of S, not the one beside the script.
        raw = guide_tests.valid_bundle(V)
        reply = guide_tests.reply_of(json.loads(raw))
        repo, commit = self.source_commit(raw, table=False)
        moved = json.loads(guide_tests.TABLE.read_text())
        for row in moved:
            if row['tool'] == 'rdy_write':
                row['ruleset'] = 'rdy:read'
        tool_table = repo / 'crates/rdy-engine/kungfu-tools.json'
        tool_table.parent.mkdir(parents=True)
        tool_table.write_text(json.dumps(moved))
        git(repo, 'add', 'crates')
        commit = commit_version(repo, V, 'moved a tool')
        bin_dir, _ = self.toolchain(reply, reply)
        self.refused(repo, commit, bin_dir, guide_tests.Agi6Binary.DIFFERS[:-1])


class ap74_t1_Builds(unittest.TestCase):
    """release-build.yml: the release builds start with the gate, on the push of S, on GitHub's own runners."""

    TARGETS = (('mac', MAC, 'macos-26'), ('linux', LINUX, 'ubuntu-26.04'), ('windows', WINDOWS, 'windows-2025'))
    JOBS = ['build-linux', 'build-mac', 'build-windows', 'checker-linux', 'checker-mac', 'checker-windows']

    def doc(self, path=BUILD_WORKFLOW):
        import yaml  # test-only, hash-pinned in tests/ci/requirements-release-producers.txt
        doc = yaml.safe_load(path.read_text())
        doc['on'] = doc.pop(True, doc.get('on'))  # PyYAML reads the key `on` as True
        return doc

    def test_ap74_t1_the_builds_start_with_the_gate(self):
        doc = self.doc()
        self.assertEqual(doc['on'], {'push': {'branches': ['rel/**']}, 'workflow_dispatch': None})
        gate = self.doc(ROOT / '.github/workflows/gate.yml')
        self.assertEqual(doc['on']['push'], gate['on']['push'], 'one push of S starts both')
        self.assertEqual(sorted(doc['jobs']), self.JOBS)
        # its own lane per ref, and a running build is never cancelled
        self.assertEqual(doc['concurrency'], {'group': 'rdy-core-build-${{ github.ref }}',
                                              'cancel-in-progress': False})
        self.assertNotIn(doc['concurrency']['group'], (gate['concurrency']['group'],))
        for short, target, runner in self.TARGETS:
            for kind, name, artifact in (('build', 'Native candidate', 'rdy-candidate-'),
                                         ('checker', 'Install checker', 'rdy-checker-')):
                with self.subTest(job=kind + '-' + short):
                    job = doc['jobs'][kind + '-' + short]
                    self.assertEqual((job['name'], job['runs-on'], job['timeout-minutes']),
                                     (name + ' (' + target + ')', runner, 50))
                    self.assertNotIn('needs', job)
                    self.assertNotIn('if', job)
                    upload = job['steps'][-1]
                    self.assertTrue(upload['uses'].startswith('actions/upload-artifact@'))
                    self.assertEqual(upload['with']['name'], artifact + target + '-a${{ github.run_attempt }}')
                    self.assertEqual(upload['with']['retention-days'], 90)
        # the candidate run builds nothing: every job that builds is in the new file
        candidate = self.doc(ROOT / '.github/workflows/release-candidate.yml')
        self.assertEqual(sorted(set(candidate['jobs']) & set(self.JOBS)), [])
        for job in candidate['jobs'].values():
            self.assertNotIn('cargo ', json.dumps(job))

    def test_ap74_t1_every_build_job_is_github_hosted(self):
        doc = self.doc()
        # no input, so no expression and no person can move a build to another machine
        self.assertIsNone(doc['on']['workflow_dispatch'])
        text = BUILD_WORKFLOW.read_text()
        for word in ('inputs.', 'self-hosted', 'rdy-gate', 'rdy-core-gate', 'vars.', 'uses: ./'):
            self.assertNotIn(word, text, word)
        hosted = ('macos-26', 'ubuntu-26.04', 'windows-2025')
        for name, job in doc['jobs'].items():
            with self.subTest(job=name):
                self.assertIn(job['runs-on'], hosted)
                self.assertNotIn('container', job)
                self.assertNotIn('uses', job)

    def test_ap74_t1_the_builds_hold_no_secret_and_no_identity_token(self):
        doc = self.doc()
        self.assertEqual(doc['permissions'], {})
        text = BUILD_WORKFLOW.read_text()
        for word in ('secrets.', 'secrets:', 'id-token', 'github.token', 'GITHUB_TOKEN', 'GH_TOKEN', 'environment:',
                     ': write', 'actions: read', 'download-artifact', 'actions/cache', 'pull_request'):
            self.assertNotIn(word, text, word)
        for name, job in doc['jobs'].items():
            with self.subTest(job=name):
                self.assertEqual(job['permissions'], {'contents': 'read'})
                self.assertNotIn('environment', job)
                self.assertNotIn('secrets', job)
                checkout = [step for step in job['steps'] if str(step.get('uses', '')).startswith('actions/checkout@')]
                self.assertEqual([step['with']['persist-credentials'] for step in checkout], [False])

    def test_ap74_t1_a_version_that_is_not_the_branch_is_refused(self):
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp, True)
        repo = tmp / 'repo'
        repo.mkdir()
        git(repo, 'init', '-q', '-b', 'main')
        commit = commit_version(repo, V, 'release')

        def refused(reason, ref, event='push', commit=commit):
            with self.assertRaises(ControllerError) as caught:
                CANDIDATE.build_version(repo, commit, ref, event)
            self.assertEqual(str(caught.exception), reason)

        self.assertEqual(CANDIDATE.build_version(repo, commit, 'refs/heads/rel/' + V, 'push'), V)
        refused('Cargo version 0.42.0 at the commit is not 0.43.0', 'refs/heads/rel/0.43.0')
        for ref in ('refs/heads/rel/test-1', 'refs/heads/main', 'refs/heads/rel/' + V + '/x', 'rel/' + V,
                    'refs/tags/candidate/v' + V):
            refused('the ref is not refs/heads/rel/<V>', ref)
        refused('the event is not push or workflow_dispatch', 'refs/heads/rel/' + V, 'pull_request')
        refused('the commit is not a full 40-hex SHA', 'refs/heads/rel/' + V, commit=commit[:12])
        refused('the Cargo version at the commit is unreadable', 'refs/heads/rel/' + V, commit='b' * 40)
        # a dispatch builds the Cargo version, whatever branch it runs on
        for ref in ('refs/heads/main', 'refs/heads/rel/0.43.0'):
            self.assertEqual(CANDIDATE.build_version(repo, commit, ref, 'workflow_dispatch'), V)
        # the command writes the version that the build step takes
        output = tmp / 'output'
        done = subprocess.run([sys.executable, '-B', str(ROOT / 'scripts/release/candidate.py'), 'build-version',
                               '--repo', str(repo), '--commit', commit, '--ref', 'refs/heads/rel/' + V,
                               '--event', 'push', '--github-output', str(output)], capture_output=True, text=True)
        self.assertEqual((done.returncode, done.stderr), (0, ''))
        self.assertEqual(output.read_text(), 'version=' + V + '\n')
        done = subprocess.run([sys.executable, '-B', str(ROOT / 'scripts/release/candidate.py'), 'build-version',
                               '--repo', str(repo), '--commit', commit, '--ref', 'refs/heads/rel/0.43.0',
                               '--event', 'push'], capture_output=True, text=True)
        self.assertEqual((done.returncode, done.stderr),
                         (1, 'release controller: Cargo version 0.42.0 at the commit is not 0.43.0\n'))
        # each of the three builds checks it before anything compiles, and takes the version from that step
        for name, job in self.doc()['jobs'].items():
            if not name.startswith('build-'):
                continue
            with self.subTest(job=name):
                steps = job['steps']
                check = [n for n, step in enumerate(steps) if 'candidate.py build-version' in step.get('run', '')]
                self.assertEqual(len(check), 1)
                step = steps[check[0]]
                self.assertEqual(step['id'], 'version')
                self.assertNotIn('if', step)
                self.assertEqual(step['env'], {'BUILD_REF': '${{ github.ref }}',
                                               'BUILD_EVENT': '${{ github.event_name }}'})
                for argument in ('--ref', '--event', '--commit', '--github-output'):
                    self.assertIn(argument, step['run'])
                self.assertFalse(any('cargo ' in earlier.get('run', '') or 'rustup ' in earlier.get('run', '')
                                     for earlier in steps[:check[0]]))
                built = [later for later in steps[check[0] + 1:] if 'candidate.py build ' in later.get('run', '')]
                self.assertEqual(built[0]['env'], {'VERSION': '${{ steps.version.outputs.version }}'})
                self.assertEqual(job['env']['COMMIT'], '${{ github.sha }}')


class FakeSigner:
    """A fake isolated test signer: a script that keeps key state as marker files."""
    SOURCE = r'''#!{exe}
import json, os, sys
log = os.environ.get('FAKE_LOG') or sys.argv[0] + '.log'
state = os.environ['RDY_REHEARSAL_STATE']
held = sys.argv[0] + '.key'
verb = sys.argv[1:]
with open(sys.argv[0] + '.calls', 'a') as calls:
    calls.write(json.dumps({'argv': verb, 'env': sorted(os.environ)}) + '\n')
mode = open(sys.argv[0] + '.mode').read().strip()
if verb == ['sign']:
    manifest = sys.stdin.buffer.read()
    open(sys.argv[0] + '.stdin', 'wb').write(manifest)
    open(os.path.join(state, 'test-key'), 'w').write('test private key marker')
    open(held, 'w').write('held test key marker')
    if mode == 'badjson':
        sys.stdout.write('{"signature": "x", "signer_line": "y", "extra": 1}')
        sys.exit(0)
    sig = '-----BEGIN SSH SIGNATURE-----\nU1NIU0lHdGVzdA==\n-----END SSH SIGNATURE-----\n'
    line = 'rdy-release namespaces="rdy-release-v1" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFakeTestRootOnly'
    sys.stdout.write(json.dumps({'signature': sig, 'signer_line': line}))
    sys.exit(0)
if verb == ['destroy']:
    if mode == 'nocleanup':
        sys.exit(1)
    if os.path.exists(held):
        os.remove(held)
    sys.exit(0)
sys.exit(64)
'''

    def __init__(self, folder, mode='ok'):
        self.path = folder / 'test-signer'
        self.path.write_text(self.SOURCE.replace('{exe}', sys.executable))
        self.path.chmod(0o700)
        Path(str(self.path) + '.mode').write_text(mode)

    def calls(self):
        p = Path(str(self.path) + '.calls')
        return [json.loads(line) for line in p.read_text().splitlines()] if p.exists() else []

    def holds_key(self):
        return Path(str(self.path) + '.key').exists()

    def stdin(self):
        return Path(str(self.path) + '.stdin').read_bytes()


def install_report(target, **change):
    report = {'binary': '/x/bin/rdy', 'version': V, 'commit': S, 'target': target, 'os': 'Test 1.0',
              'checks': [{'name': n, 'passed': True} for n in REHEARSE.CHECK_NAMES], 'skipped': 0}
    report.update(change)
    return json.dumps(report).encode()


class rsig4_Rehearsal(Fixture):
    def candidate_zip(self, tamper=None):
        out = self.tmp / 'candidate'
        if out.exists():
            out = self.tmp / ('candidate-' + str(len(list(self.tmp.iterdir()))))
        candidate, out = self.assemble({MAC: self.build_input(MAC), LINUX: self.build_input(LINUX)}, out)
        members = [(p.name, p.read_bytes()) for p in sorted(out.iterdir())]
        if tamper:
            members = tamper(members)
        folder = self.tmp / ('cand-' + str(len(list(self.tmp.iterdir()))))
        folder.mkdir()
        digest = artifact_zip(folder / 'candidate.zip', members)
        return folder / 'candidate.zip', digest, candidate

    def checker(self, seen, report=None, raises=None):
        def run(argv, boundary):
            seen.append({'argv': argv, 'files': {p.name: p.read_bytes() for p in Path(argv[argv.index('--download') + 1]).iterdir()},
                         'mode': Path(argv[argv.index('--download') + 1]).stat().st_mode & 0o777, 'boundary': boundary})
            if raises:
                raise raises
            return report if report is not None else install_report(argv[argv.index('--target') + 1])
        return run

    def test_rsig4_rehearsal_uses_exact_bytes_and_erases_test_state(self):
        zpath, digest, candidate = self.candidate_zip()
        signer = FakeSigner(self.tmp)
        seen = []
        work = self.tmp / 'work'
        work.mkdir(mode=0o700)
        out = self.tmp / 'receipt.json'
        env = {'PATH': os.environ['PATH'], 'HOME': str(self.tmp), 'LANG': 'C.UTF-8'}
        receipt = REHEARSE.rehearse(zpath, digest, candidate['manifest_sha256'], LINUX, signer=[str(signer.path)],
                                    workdir=work, out=out, checker=self.checker(seen), env=env)
        manifest = (self.tmp / 'candidate' / 'SHA256SUMS').read_bytes()
        # the signer saw exactly the fixed manifest and nothing else
        self.assertEqual(signer.stdin(), manifest)
        self.assertEqual([c['argv'] for c in signer.calls()], [['sign'], ['destroy']])
        for call in signer.calls():
            self.assertFalse([k for k in call['env'] if k.startswith(('AWS_', 'ACTIONS_', 'GITHUB_'))], call['env'])
        # the checker ran on the exact candidate bytes with the test signature, inside the boundary
        self.assertEqual(len(seen), 1)
        files = seen[0]['files']
        name = CANDIDATE.archive_name(V, LINUX)
        self.assertEqual(sorted(files), sorted([name, 'SHA256SUMS', 'SHA256SUMS.sig']))
        self.assertEqual(files[name], self.archives[LINUX])
        self.assertEqual(files['SHA256SUMS'], manifest)
        self.assertEqual(seen[0]['mode'], 0o700)
        argv = seen[0]['argv']
        self.assertEqual(argv[argv.index('--signer-line') + 1][:12], 'rdy-release ')
        self.assertEqual(argv[argv.index('--commit') + 1], S)
        self.assertEqual(argv[argv.index('--version') + 1], V)
        self.assertTrue(argv[argv.index('--prefix') + 1].endswith('/rdy-' + V))
        # test state is destroyed: the signer's key, the boundary and every test file
        self.assertFalse(signer.holds_key())
        self.assertEqual(list(work.iterdir()), [])
        # only the sanitized receipt leaves
        data = out.read_bytes()
        self.assertEqual(data, CANDIDATE.canonical(receipt))
        self.assertNotIn(b'SSH SIGNATURE', data)
        self.assertNotIn(b'ssh-ed25519', data)
        self.assertNotIn(b'FakeTestRootOnly', data)
        self.assertEqual(sorted(receipt), ['archive', 'cleanup', 'commit', 'install', 'manifest_sha256', 'schema',
                                           'session', 'target', 'version'])
        self.assertIsNone(receipt['session'])
        self.assertEqual(receipt['archive'], {'name': name, 'sha256': sha(self.archives[LINUX]),
                                              'size': len(self.archives[LINUX])})
        self.assertEqual(receipt['install']['checks'], [{'name': n, 'passed': True} for n in REHEARSE.CHECK_NAMES])
        self.assertEqual(receipt['install']['skipped'], 0)
        self.assertEqual(receipt['install']['report_sha256'], sha(install_report(LINUX)))
        self.assertEqual(receipt['cleanup'], 'destroyed')

        def refused(reason, zp=zpath, dg=digest, manifest_sha=candidate['manifest_sha256'], mode='ok',
                    checker=None, environment=env, signed=False):
            fake = FakeSigner(Path(tempfile.mkdtemp(dir=self.tmp)), mode)
            receipt_path = self.tmp / 'refused.json'
            with self.assertRaises(ControllerError) as caught:
                REHEARSE.rehearse(zp, dg, manifest_sha, LINUX, signer=[str(fake.path)], workdir=work,
                                  out=receipt_path, checker=checker or self.checker([]), env=environment)
            self.assertEqual(str(caught.exception), reason)
            self.assertFalse(receipt_path.exists())
            self.assertEqual(list(work.iterdir()), [])
            self.assertEqual(bool(fake.calls()), signed)
            return fake

        # bytes are checked before the signer runs
        refused('the candidate artifact does not match its artifact digest', dg='sha256:' + 'e' * 64)
        refused('the candidate manifest does not match the expected manifest digest', manifest_sha='f' * 64)

        def swap(members):
            return [(n, self.archives[MAC] if n == name else d) for n, d in members]
        tz, tdigest, _ = self.candidate_zip(swap)
        refused('the candidate archives do not match their manifest', zp=tz, dg=tdigest)
        tz, tdigest, _ = self.candidate_zip(lambda m: m + [('SHA256SUMS.sig', b'old')])
        refused('the candidate artifact is not exactly its archives, SHA256SUMS and candidate.json', zp=tz, dg=tdigest)
        # never with KMS or OIDC in reach
        for key in ('AWS_ACCESS_KEY_ID', 'AWS_ROLE_ARN', 'ACTIONS_ID_TOKEN_REQUEST_URL', 'RDY_RELEASE_KEY_ARN'):
            refused('the rehearsal environment holds release credentials or KMS settings',
                    environment=dict(env, **{key: 'x'}))
        # a bad signer answer, a failed check, a cancellation: all destroy the test state
        fake = refused("unknown field 'extra'", mode='badjson', signed=True)
        self.assertFalse(fake.holds_key())
        self.assertEqual([c['argv'] for c in fake.calls()], [['sign'], ['destroy']])
        fake = refused('the x86_64-unknown-linux-gnu install check did not pass all six checks',
                       checker=self.checker([], report=install_report(LINUX, skipped=1)), signed=True)
        self.assertFalse(fake.holds_key())
        fake = refused('the x86_64-unknown-linux-gnu install check did not pass all six checks',
                       checker=self.checker([], report=install_report(
                           LINUX, checks=[{'name': n, 'passed': n != 'mcp'} for n in REHEARSE.CHECK_NAMES])), signed=True)
        fake = refused('the x86_64-unknown-linux-gnu install report does not match commit',
                       checker=self.checker([], report=install_report(LINUX, commit='b' * 40)), signed=True)
        fake = refused('the rehearsal was cancelled; its test state was destroyed',
                       checker=self.checker([], raises=KeyboardInterrupt()), signed=True)
        self.assertFalse(fake.holds_key())
        fake = refused('the rehearsal was cancelled; its test state was destroyed',
                       checker=self.checker([], raises=REHEARSE.Cancelled()), signed=True)
        self.assertFalse(fake.holds_key())
        # a cleanup failure is never a success, and says test state may remain
        fake = refused('rehearsal cleanup failed; test state may remain', mode='nocleanup', signed=True)
        self.assertTrue(fake.holds_key())
        fake = refused('rehearsal cleanup failed; test state may remain', mode='nocleanup',
                       checker=self.checker([], raises=KeyboardInterrupt()), signed=True)
        # the receipt path is never overwritten
        out2 = self.tmp / 'exists.json'
        out2.write_text('x')
        with self.assertRaises(ControllerError) as caught:
            REHEARSE.rehearse(zpath, digest, candidate['manifest_sha256'], LINUX, signer=[str(signer.path)],
                              workdir=work, out=out2, checker=self.checker([]), env=env)
        self.assertEqual(str(caught.exception), 'the receipt file already exists')

    def test_rsig4_tutorial_receipts_bind_each_target(self):
        candidate, _ = self.assemble({MAC: self.build_input(MAC), LINUX: self.build_input(LINUX)})

        def entry(target, **change):
            value = {'target': target, 'agent': 'claude-code', 'model': 'claude-sonnet-5', 'effort': 'medium',
                     'session': 'session-' + target, 'tutorial_revision': 'c' * 40,
                     'steps': [{'id': 'install', 'result': 'pass'}, {'id': 'first-write', 'result': 'pass'}],
                     'archive_sha256': sha(self.archives.get(target, b'')), 'manifest_sha256': candidate['manifest_sha256'],
                     'result': 'pass'}
            value.update(change)
            return value

        good = [entry(LINUX), entry(MAC)]
        sealed = REHEARSE.check_tutorials(good, candidate)
        self.assertEqual([t['target'] for t in sealed], [MAC, LINUX])
        self.assertEqual(sealed[0], entry(MAC))

        def refused(entries, reason):
            with self.assertRaises(ControllerError) as caught:
                REHEARSE.check_tutorials(entries, candidate)
            self.assertEqual(str(caught.exception), reason)

        refused([entry(MAC)], 'the tutorials need exactly one entry per target')
        refused([entry(MAC), entry(MAC, session='other')], 'the tutorials need exactly one entry per target')
        refused([entry(MAC), entry(LINUX), entry('x86_64-pc-windows-msvc')],
                'the tutorials need exactly one entry per target')
        refused([entry(MAC, archive_sha256=sha(self.archives[LINUX])), entry(LINUX)],
                'the aarch64-apple-darwin tutorial did not use its candidate archive')
        refused([entry(MAC), entry(LINUX, manifest_sha256='d' * 64)],
                'the x86_64-unknown-linux-gnu tutorial did not use the candidate manifest')
        refused([entry(MAC, session='same'), entry(LINUX, session='same')],
                'each tutorial needs its own fresh session')
        refused([entry(MAC, steps=[{'id': 'install', 'result': 'fail'}]), entry(LINUX)],
                'the aarch64-apple-darwin tutorial did not pass every step')
        refused([entry(MAC, result='fail'), entry(LINUX)], 'the aarch64-apple-darwin tutorial did not pass every step')
        refused([entry(MAC, steps=[]), entry(LINUX)], 'the aarch64-apple-darwin tutorial steps are not 1 to 256 entries')
        refused([entry(MAC, steps=[{'id': str(i), 'result': 'pass'} for i in range(257)]), entry(LINUX)],
                'the aarch64-apple-darwin tutorial steps are not 1 to 256 entries')
        refused([entry(MAC, steps=[{'id': 'a', 'result': 'pass'}, {'id': 'a', 'result': 'pass'}]), entry(LINUX)],
                'the aarch64-apple-darwin tutorial repeats a step id')
        refused([entry(MAC, effort='high'), entry(LINUX)], 'the aarch64-apple-darwin tutorial is not a fresh Sonnet/medium session')
        refused([entry(MAC, model='claude-opus-5'), entry(LINUX)],
                'the aarch64-apple-darwin tutorial is not a fresh Sonnet/medium session')
        refused([entry(MAC, tutorial_revision=''), entry(LINUX)], 'the tutorial_revision is empty')
        refused([entry(MAC, sessions='x'), entry(LINUX)], "unknown field 'sessions'; did you mean 'session'?")
        missing = entry(MAC)
        del missing['agent']
        refused([missing, entry(LINUX)], "missing field 'agent'")
        refused([entry(MAC, steps=[{'id': 'a', 'result': True}]), entry(LINUX)],
                'the aarch64-apple-darwin tutorial step result is not pass or fail')
        refused([entry(MAC, session='s' * 257), entry(LINUX)], 'the session is longer than 256 bytes')

        # the CLI reads the receipts file and the candidate record, and prints the sealed list
        receipts = self.tmp / 'tutorials.json'
        receipts.write_bytes(CANDIDATE.canonical(good))
        cand = self.tmp / 'candidate' / 'candidate.json'
        result = subprocess.run([sys.executable, '-B', str(ROOT / 'scripts/release/rehearse.py'), 'tutorials',
                                 '--candidate', str(cand), '--receipts', str(receipts)],
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.assertEqual((result.returncode, result.stderr), (0, b''))
        self.assertEqual(result.stdout, CANDIDATE.canonical(sealed))
        receipts.write_bytes(CANDIDATE.canonical([entry(MAC)]))
        result = subprocess.run([sys.executable, '-B', str(ROOT / 'scripts/release/rehearse.py'), 'tutorials',
                                 '--candidate', str(cand), '--receipts', str(receipts)],
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.assertEqual((result.returncode, result.stdout),
                         (1, b''))
        self.assertEqual(result.stderr, b'release controller: the tutorials need exactly one entry per target\n')
        result = subprocess.run([sys.executable, '-B', str(ROOT / 'scripts/release/rehearse.py'), 'tutorials',
                                 '--candidate', str(cand)], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.assertEqual(result.returncode, 2)


if __name__ == '__main__':
    unittest.main()
