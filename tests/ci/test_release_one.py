"""Release 1 candidate contracts (relc1): three native builds, the frozen sample, the plain names and
the Windows build. No network, GitHub write, key or signature."""
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
import zipfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
import test_release_candidate as base  # noqa: E402

CANDIDATE = base.CANDIDATE
ControllerError = base.ControllerError
V, S, RUN_ID, ATTEMPT = base.V, base.S, base.RUN_ID, base.ATTEMPT
BUILD_RUN_ID, GATE_RUN_ID = base.BUILD_RUN_ID, base.GATE_RUN_ID
MAC, WIN, LINUX = CANDIDATE.RELEASE_TARGETS
SAMPLE = b'a bounded synthetic stand-in for the frozen sample dump\n'
sha = base.sha


def name_of(target):
    return 'rdy-' + V + '-' + target + '.tar.gz'


def plain_archive(target, binary=b'\x7fELF rdy release binary /rdy/crates/rdy-cli/src/main.rs\n'):
    stem = 'rdy-' + V + '-' + target
    exe = 'rdy.exe' if target == WIN else 'rdy'
    return base.tar_gz([(stem, None, 'dir'), (stem + '/' + exe, binary, 'file'),
                        (stem + '/LICENSE-MIT', b'MIT\n', 'file'),
                        (stem + '/LICENSE-APACHE', b'Apache\n', 'file'),
                        (stem + '/THIRD-PARTY-NOTICES.txt', b'notices\n', 'file')])


def receipt_of(target, data, **change):
    receipt = base.build_receipt(target, data)
    receipt['archive']['name'] = name_of(target)
    receipt.update(change)
    return receipt


class Release(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.archives = {t: plain_archive(t) for t in CANDIDATE.RELEASE_TARGETS}
        self.source = self.tmp / 'source'
        self.write_sample()

    def write_sample(self, data=SAMPLE, freeze=None):
        folder = self.source / 'samples' / 'tally'
        folder.mkdir(parents=True, exist_ok=True)
        (folder / 'tally.rdydump').write_bytes(data)
        record = {'sha256': sha(SAMPLE), 'size': len(SAMPLE)} if freeze is None else freeze
        (folder / 'freeze.json').write_bytes(base.plain_json(record))

    def build_input(self, target, receipt=None, extra=(), name=None, artifact_id=None):
        folder = self.tmp / ('in-' + target + '-' + str(len(list(self.tmp.iterdir()))))
        folder.mkdir()
        archive = self.archives[target]
        receipt = receipt_of(target, archive) if receipt is None else receipt
        members = [(name or name_of(target), archive),
                   ('build-' + target + '.json', base.plain_json(receipt))] + list(extra)
        digest = base.artifact_zip(folder / 'artifact.zip', members)
        return (folder, artifact_id or 100 + CANDIDATE.RELEASE_TARGETS.index(target), digest)

    def inputs(self):
        return {t: self.build_input(t) for t in CANDIDATE.RELEASE_TARGETS}

    def assemble(self, inputs=None, out=None, source=None, **runs):
        out = out or self.tmp / 'candidate'
        runs = dict(base.release_runs(self.tmp, CANDIDATE.RELEASE_TARGETS), **runs)
        return CANDIDATE.assemble(inputs or self.inputs(), version=V, commit=S, run_id=RUN_ID,
                                  run_attempt=ATTEMPT, out=out, source=source or self.source, **runs), out

    def refused(self, reason, **kw):
        out = self.tmp / ('out-' + str(len(list(self.tmp.iterdir()))))
        with self.assertRaises(ControllerError) as caught:
            self.assemble(out=out, **kw)
        self.assertEqual(str(caught.exception), reason)
        self.assertFalse(out.exists(), 'a refused candidate leaves no output')


class relc1_Candidate(Release):
    def test_relc1_candidate_assembles_three_builds_and_frozen_sample(self):
        record, out = self.assemble()
        names = [name_of(t) for t in (MAC, WIN, LINUX)] + ['tally.rdydump']
        manifest = ''.join(sha(self.archives[t]) + '  ' + name_of(t) + '\n' for t in (MAC, WIN, LINUX))
        manifest += sha(SAMPLE) + '  tally.rdydump\n'
        self.assertEqual((out / 'SHA256SUMS').read_bytes(), manifest.encode())
        self.assertEqual(sorted(p.name for p in out.iterdir()), sorted(names + ['SHA256SUMS', 'candidate.json']))
        self.assertEqual((out / 'tally.rdydump').read_bytes(), SAMPLE)
        for target in (MAC, WIN, LINUX):
            self.assertEqual((out / name_of(target)).read_bytes(), self.archives[target])
        self.assertEqual(record['schema'], 3)
        self.assertEqual([a['name'] for a in record['artifacts']], names)
        self.assertEqual(record['manifest_sha256'], sha(manifest.encode()))
        self.assertEqual(record['sample'], {'name': 'tally.rdydump', 'source': 'samples/tally/tally.rdydump',
                                            'commit': S, 'sha256': sha(SAMPLE), 'size': len(SAMPLE),
                                            'freeze_sha256': sha(base.plain_json({'sha256': sha(SAMPLE),
                                                                                 'size': len(SAMPLE)}))})
        self.assertEqual([b['target'] for b in record['builds']], [MAC, WIN, LINUX])
        self.assertEqual((out / 'candidate.json').read_bytes(), CANDIDATE.canonical(record))
        self.assertEqual(CANDIDATE.load_release_candidate((out / 'candidate.json').read_bytes()), record)
        self.assertLess(len(manifest), CANDIDATE.MANIFEST_MAX)

    def test_relc1_candidate_without_a_sample_folder_has_no_sample_entry(self):
        shutil.rmtree(self.source / 'samples')
        record, out = self.assemble()
        names = [name_of(t) for t in (MAC, WIN, LINUX)]
        manifest = ''.join(sha(self.archives[t]) + '  ' + name_of(t) + '\n' for t in (MAC, WIN, LINUX))
        self.assertEqual((out / 'SHA256SUMS').read_bytes(), manifest.encode())
        self.assertEqual(sorted(p.name for p in out.iterdir()), sorted(names + ['SHA256SUMS', 'candidate.json']))
        self.assertEqual(record['schema'], 3)
        self.assertNotIn('sample', record)
        self.assertEqual([a['name'] for a in record['artifacts']], names)
        self.assertEqual(CANDIDATE.load_release_candidate((out / 'candidate.json').read_bytes()), record)

    def test_relc1_candidate_bounds_are_one_checked_calculation(self):
        self.assertEqual(CANDIDATE.ARCHIVE_MAX, 536870912)
        self.assertEqual(CANDIDATE.SAMPLE_MAX, 16777216)
        self.assertEqual(CANDIDATE.RECORD_MAX, 65536)
        self.assertEqual(CANDIDATE.MANIFEST_MAX, 1024)
        self.assertEqual(CANDIDATE.ZIP_MAX, 1628569600)
        self.assertEqual(CANDIDATE.ZIP_MAX, 3 * 536870912 + 16777216 + 2 * 65536 + 1048576)

    def test_relc1_candidate_refuses_a_missing_or_wrong_sample(self):
        (self.source / 'samples/tally/tally.rdydump').unlink()
        self.refused('the frozen sample samples/tally/tally.rdydump is missing at the commit')
        self.write_sample()
        (self.source / 'samples/tally/freeze.json').unlink()
        self.refused('the sample freeze record samples/tally/freeze.json is missing at the commit')
        self.write_sample(data=SAMPLE + b'x')
        self.refused('the sample does not match its freeze record')
        self.write_sample(freeze={'sha256': sha(SAMPLE), 'size': 1})
        self.refused('the sample does not match its freeze record')
        self.write_sample(freeze={'sha256': 'A' * 64, 'size': len(SAMPLE)})
        self.refused('the sample freeze record is malformed')
        self.write_sample(freeze={'size': len(SAMPLE)})
        self.refused('the sample freeze record is malformed')
        (self.source / 'samples/tally/freeze.json').write_bytes(b'{"sha256": 1.5}')
        self.refused('evidence holds a float')
        # a link in place of the sample is never followed
        self.write_sample()
        real = self.tmp / 'real'
        real.write_bytes(SAMPLE)
        (self.source / 'samples/tally/tally.rdydump').unlink()
        (self.source / 'samples/tally/tally.rdydump').symlink_to(real)
        self.refused('the frozen sample samples/tally/tally.rdydump is missing at the commit')

    def test_relc1_candidate_refuses_an_oversized_sample_before_reading_it(self):
        path = self.source / 'samples/tally/tally.rdydump'
        with open(str(path), 'wb') as handle:
            handle.truncate(CANDIDATE.SAMPLE_MAX + 1)
        self.refused('the frozen sample is larger than 16777216 bytes')
        with open(str(path), 'wb') as handle:
            handle.truncate(CANDIDATE.SAMPLE_MAX)
        digest = hashlib.sha256(b'\0' * CANDIDATE.SAMPLE_MAX).hexdigest()
        self.write_sample(data=path.read_bytes(), freeze={'sha256': digest, 'size': CANDIDATE.SAMPLE_MAX})
        record, out = self.assemble()
        self.assertEqual(record['sample']['size'], CANDIDATE.SAMPLE_MAX)

    def test_relc1_candidate_needs_exactly_the_three_builds(self):
        good = self.inputs()
        names = 'aarch64-apple-darwin, x86_64-pc-windows-msvc and x86_64-unknown-linux-gnu'
        reason = 'the candidate needs exactly the ' + names + ' builds'
        for drop in (MAC, WIN, LINUX):
            self.refused(reason, inputs={t: v for t, v in good.items() if t != drop})
        self.refused(reason, inputs=dict(good, **{'x86_64-apple-darwin': good[MAC]}))
        # the preview archive name is not the Release 1 name
        self.refused('the ' + WIN + ' artifact is not exactly its archive and build receipt',
                     inputs=dict(good, **{WIN: self.build_input(WIN, name=base.CANDIDATE.archive_name(V, LINUX))}))
        self.refused('the ' + WIN + ' artifact is not exactly its archive and build receipt',
                     inputs=dict(good, **{WIN: self.build_input(WIN, name='rdy-' + V + '-preview-' + WIN + '.tar.gz')}))
        self.refused('two builds share one artifact id',
                     inputs=dict(good, **{WIN: self.build_input(WIN, artifact_id=100)}))
        self.refused('the ' + WIN + ' archive does not match its build receipt',
                     inputs=dict(good, **{WIN: self.build_input(WIN, receipt=receipt_of(
                         WIN, self.archives[WIN], archive={'name': name_of(WIN), 'sha256': 'd' * 64,
                                                           'size': len(self.archives[WIN])}))}))
        self.refused('the ' + WIN + ' build receipt does not match commit',
                     inputs=dict(good, **{WIN: self.build_input(WIN, receipt=receipt_of(
                         WIN, self.archives[WIN], commit='b' * 40))}))
        self.refused("unknown field 'fast_gate'",
                     inputs=dict(good, **{WIN: self.build_input(WIN, receipt=receipt_of(
                         WIN, self.archives[WIN], fast_gate=dict(base.FAST_GATE)))}))

    def test_relc1_candidate_refuses_a_second_copy_of_an_output(self):
        self.assemble()
        with self.assertRaises(ControllerError) as caught:
            self.assemble(out=self.tmp / 'candidate')
        self.assertEqual(str(caught.exception), 'the output directory already exists')

    def test_relc1_historical_two_target_assembly_still_works(self):
        record = CANDIDATE.assemble({MAC: base.Fixture.build_input(self.hist(), MAC),
                                     LINUX: base.Fixture.build_input(self.hist(), LINUX)},
                                    version=V, commit=S, run_id=RUN_ID, run_attempt=ATTEMPT,
                                    out=self.tmp / 'historical', **base.release_runs(self.tmp, (MAC, LINUX)))
        self.assertEqual(record['schema'], 1)
        self.assertEqual(len(record['artifacts']), 2)

    def hist(self):
        class Shim:
            pass
        shim = Shim()
        shim.tmp = self.tmp
        shim.archives = {MAC: base.release_archive(MAC), LINUX: base.release_archive(LINUX)}
        return shim


class ap74_t1_Assembly(Release):
    """The assembly takes the builds of the build run and the counts of the gate run."""

    def test_ap74_t1_assembly_refuses_a_receipt_of_another_run(self):
        good = self.inputs()
        # the candidate run's own id, another run, or an attempt the build run has not made is no build of it
        for target in (MAC, WIN, LINUX):
            for change, key in (({'run_id': RUN_ID}, 'run_id'), ({'run_id': BUILD_RUN_ID + 1}, 'run_id'),
                                ({'run_attempt': ATTEMPT + 1}, 'run_attempt')):
                with self.subTest(target=target, change=change):
                    receipt = receipt_of(target, self.archives[target], **change)
                    self.refused('the ' + target + ' build receipt does not match ' + key,
                                 inputs=dict(good, **{target: self.build_input(target, receipt=receipt)}))
        # the bound is the build run's attempt, not the candidate run's
        late = {t: self.build_input(t, receipt=receipt_of(t, self.archives[t], run_attempt=5))
                for t in CANDIDATE.RELEASE_TARGETS}
        record, _ = self.assemble(inputs=late, build_run_attempt=5)
        self.assertEqual((record['run_attempt'], [b['artifact']['name'] for b in record['builds']]),
                         (ATTEMPT, ['rdy-candidate-' + t + '-a5' for t in (MAC, WIN, LINUX)]))

    def test_ap74_t1_assembly_refuses_missing_or_failed_gate_counts(self):
        good = base.gate_counts(self.tmp, CANDIDATE.RELEASE_TARGETS)
        failed = self.tmp / 'failed.json'
        for target in (MAC, WIN, LINUX):
            missing = {t: f for t, f in good.items() if t != target}
            self.refused('the candidate needs exactly the aarch64-apple-darwin, x86_64-pc-windows-msvc and '
                         'x86_64-unknown-linux-gnu fast gate counts', fast_gates=missing)
            self.refused('the ' + target + ' fast gate counts are missing',
                         fast_gates=dict(good, **{target: self.tmp / 'absent.json'}))
            for change, reason in (
                    ({'failed': 1}, 'did not pass with every prerequisite'),
                    ({'passed': 0}, 'did not pass with every prerequisite'),
                    ({'prerequisite_skipped': 1}, 'did not pass with every prerequisite')):
                failed.write_bytes(base.plain_json(dict(base.FAST_GATE, **change)))
                self.refused('the ' + target + ' fast gate ' + reason, fast_gates=dict(good, **{target: failed}))
            for data, reason in ((base.plain_json(dict(base.FAST_GATE, passed=1.0)), 'evidence holds a float'),
                                 (b'{', 'evidence is not JSON'),
                                 (b' ' * (CANDIDATE.RECORD_MAX + 1), 'evidence is larger than 65536 bytes')):
                failed.write_bytes(data)
                self.refused(reason, fast_gates=dict(good, **{target: failed}))
        # a link is not a downloaded count file
        link = self.tmp / 'link.json'
        link.symlink_to(good[MAC])
        self.refused('the ' + MAC + ' fast gate counts are missing', fast_gates=dict(good, **{MAC: link}))
        # the counts are checked before anything is written: not even the output folder is made
        made = []
        real = CANDIDATE.assemble_into
        import unittest.mock as mock
        with mock.patch.object(CANDIDATE, 'assemble_into', lambda *a, **k: made.append(1) or real(*a, **k)):
            failed.write_bytes(base.plain_json(dict(base.FAST_GATE, failed=1)))
            self.refused('the ' + LINUX + ' fast gate did not pass with every prerequisite',
                         fast_gates=dict(good, **{LINUX: failed}))
        self.assertEqual(made, [])
        for bad in ({'gate_run_id': 0}, {'build_run_id': 0}, {'build_run_attempt': True}):
            self.refused('the gate run, the build run and its attempt are not positive integers', **bad)

    def test_ap74_t1_the_record_names_both_runs(self):
        counts = {t: dict(base.FAST_GATE, passed=100 + n) for n, t in enumerate(CANDIDATE.RELEASE_TARGETS)}
        record, out = self.assemble(fast_gates=base.gate_counts(self.tmp / 'own', CANDIDATE.RELEASE_TARGETS, counts))
        self.assertEqual((record['schema'], record['run_id'], record['gate_run_id'], record['build_run_id']),
                         (3, RUN_ID, GATE_RUN_ID, BUILD_RUN_ID))
        # each build keeps its target's counts of the gate run
        self.assertEqual({b['target']: b['fast_gate'] for b in record['builds']}, counts)
        raw = (out / 'candidate.json').read_bytes()
        self.assertEqual(CANDIDATE.load_release_candidate(raw), record)

        def refused(value, reason='the candidate record is malformed'):
            with self.assertRaises(ControllerError) as caught:
                CANDIDATE.load_release_candidate(CANDIDATE.canonical(value))
            self.assertEqual(str(caught.exception), reason)

        refused(dict(record, schema=2))
        for key in ('gate_run_id', 'build_run_id'):
            refused({k: v for k, v in record.items() if k != key}, "missing field '" + key + "'")
            for value in (0, True, '8001', None):
                refused(dict(record, **{key: value}))
        # the command takes the same facts
        files = base.gate_counts(self.tmp / 'own', CANDIDATE.RELEASE_TARGETS, counts)
        argv = ['assemble', '--version', V, '--commit', S, '--run-id', str(RUN_ID), '--run-attempt', str(ATTEMPT),
                '--gate-run-id', str(GATE_RUN_ID), '--build-run-id', str(BUILD_RUN_ID), '--build-run-attempt',
                str(ATTEMPT), '--source', str(self.source), '--out', str(self.tmp / 'cli')]
        for target, (folder, ident, digest) in self.inputs().items():
            argv += ['--input', target + '=' + str(folder) + ',' + str(ident) + ',' + digest,
                     '--fast-gate', target + '=' + str(files[target])]
        done = subprocess.run([sys.executable, '-B', str(base.ROOT / 'scripts/release/candidate.py')] + argv,
                              capture_output=True)
        self.assertEqual((done.returncode, done.stderr), (0, b''))
        self.assertEqual((self.tmp / 'cli' / 'candidate.json').read_bytes(), raw)


class relc1_Windows(Release):
    def test_relc1_windows_remaps_are_windows_paths(self):
        flags = CANDIDATE.remap_flags(home='C:\\Users\\runneradmin', cargo_home='C:\\Users\\runneradmin\\.cargo',
                                      rustup_home='C:\\Users\\runneradmin\\.rustup', source='D:\\a\\_temp\\w\\src',
                                      target_dir='D:\\a\\_temp\\w\\target', windows=True)
        self.assertEqual(flags, ['--remap-path-prefix=C:\\Users\\runneradmin=/build',
                                 '--remap-path-prefix=C:\\Users\\runner=/build',
                                 '--remap-path-prefix=C:\\Users\\runneradmin\\.cargo=/cargo',
                                 '--remap-path-prefix=C:\\Users\\runneradmin\\.rustup=/rustup',
                                 '--remap-path-prefix=D:\\a\\_temp\\w\\src=/rdy',
                                 '--remap-path-prefix=D:\\a\\_temp\\w\\target=/target'])
        for bad in ('C:Users', 'relative\\path', '/posix/path', 'C:\\a b', 'C:\\a=b', 'C:\\'):
            with self.assertRaises(ControllerError) as caught:
                CANDIDATE.remap_flags(home=bad, cargo_home='C:\\c', rustup_home='C:\\r', source='C:\\s',
                                      target_dir='C:\\t', windows=True)
            self.assertEqual(str(caught.exception), 'a build path is not a plain absolute path')
        # a POSIX path is not a Windows build path, and a Windows path is not a POSIX one
        with self.assertRaises(ControllerError):
            CANDIDATE.remap_flags(home='C:\\Users\\x', cargo_home='/c', rustup_home='/r', source='/s',
                                  target_dir='/t')

    def test_relc1_windows_archive_is_scanned_in_utf8_and_utf16(self):
        path = self.tmp / name_of(WIN)
        path.write_bytes(self.archives[WIN])
        self.assertEqual(CANDIDATE.inspect_archive(path, V, WIN, extra=['D:\\a\\_temp\\w']), 0)
        filler = b'\0' * (CANDIDATE.SCAN_CHUNK - 3)
        leaks = [b'panic at C:\\Users\\runneradmin\\.cargo\\registry\\x.rs',
                 b'C:/Users/runner/work/rdy/src/main.rs',
                 'C:\\Users\\dev\\Repo'.encode('utf-16-le'),
                 'C:/Users/dev/Repo'.encode('utf-16-le'),
                 b'built in D:\\a\\_temp\\w\\src\\crates',
                 'D:\\a\\_temp\\w\\target'.encode('utf-16-le'),
                 filler + b'C:\\Users\\split']
        for leak in leaks:
            path.write_bytes(plain_archive(WIN, leak))
            with self.assertRaises(ControllerError) as caught:
                CANDIDATE.inspect_archive(path, V, WIN, extra=['D:\\a\\_temp\\w'])
            self.assertEqual(str(caught.exception), 'the ' + WIN + ' binary holds 1 host path', leak)
            self.assertNotIn('runner', str(caught.exception))
        # the archive holds rdy.exe under the plain stem, and nothing else is the binary
        stem = 'rdy-' + V + '-' + WIN
        for members in ([(stem + '/rdy', b'a', 'file')],
                        [(stem + '/rdy.exe', b'a', 'file'), (stem + '/rdy.exe', b'b', 'file')],
                        [('rdy-' + V + '-preview-' + WIN + '/rdy.exe', b'a', 'file')],
                        [(stem + '/rdy.exe', '/etc/passwd', 'link')]):
            path.write_bytes(base.tar_gz(members))
            with self.assertRaises(ControllerError) as caught:
                CANDIDATE.inspect_archive(path, V, WIN, extra=[])
            self.assertEqual(str(caught.exception), 'the ' + WIN + ' archive is not one packaged release')


if __name__ == '__main__':
    unittest.main()
