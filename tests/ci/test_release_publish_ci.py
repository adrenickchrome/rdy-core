"""The publish step of the candidate run (scripts/ci/release_publish.py), with a fake transport and a fake crate
fetch. Nothing here reaches GitHub or crates.io, holds a token or a key, or writes outside a temporary folder."""
import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import sysconfig
import tempfile
import unittest
import urllib.parse

ROOT = Path(__file__).resolve().parents[2]


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, ROOT / path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module  # the script imports candidate.py: one module, one error class
    spec.loader.exec_module(module)
    return module


CANDIDATE = load('candidate', 'scripts/release/candidate.py')
PUBLISH = load('release_publish', 'scripts/ci/release_publish.py')

V = '0.42.0'
REPO = 'adrenickchrome/rdy-core'
TOKEN = 'gh' + 's_' + 'Zq9' + 'x' * 5 + 'Lm2' + 'T' * 5 + 'r8' + 'k' * 4 + 'W3' + 'vB' * 4 + 'n7' + 'c' * 3 + 'D4yJ'  # built so the source holds no token shape
RELEASE_ID = 7001
RUN_ID = 4242
GATE_RUN_ID, BUILD_RUN_ID = 4240, 4241
API = 'api.github.com'
UPLOADS = 'uploads.github.com'
CRATES = {'imbl-7.0.2.crate': b'the imbl crate bytes\n', 'imbl-sized-chunks-0.2.0.crate': b'the sized chunks bytes\n'}
SAMPLE = b'the frozen tally sample\n'
NOTES = 'rdy 0.42.0\n\nThe release notes, with a non-ASCII word: caf\u00e9.\n'


def sha(data):
    return hashlib.sha256(data).hexdigest()


def git(repo, *args):
    env = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1',
               GIT_AUTHOR_NAME='t', GIT_AUTHOR_EMAIL='t@example.invalid',
               GIT_COMMITTER_NAME='t', GIT_COMMITTER_EMAIL='t@example.invalid')
    done = subprocess.run(['git', '-C', str(repo)] + list(args), check=True, env=env,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    return done.stdout.decode().strip()


def cargo_lock(checksums):
    blocks = ['version = 4\n']
    for file, checksum in sorted(checksums.items()):
        name, version = file[:-len('.crate')].rsplit('-', 1)
        blocks.append('[[package]]\nname = "%s"\nversion = "%s"\nsource = "registry+https://github.com/rust-lang/'
                      'crates.io-index"\nchecksum = "%s"\n' % (name, version, checksum))
    blocks.append('[[package]]\nname = "rdy-core"\nversion = "' + V + '"\n')
    return '\n'.join(blocks).encode()


def asset_names():
    return ([CANDIDATE.release_archive_name(V, t) for t in CANDIDATE.RELEASE_TARGETS]
            + [CANDIDATE.SAMPLE_NAME, 'SHA256SUMS', 'SHA256SUMS.sig'] + sorted(CRATES))


class Fixture(unittest.TestCase):
    """A git checkout with Cargo.lock and release/notes.md at S, and the candidate folder of that commit."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, str(self.tmp), True)
        self.checkout = self.tmp / 'checkout'
        self.make_checkout(NOTES.encode(), cargo_lock({n: sha(d) for n, d in CRATES.items()}))
        self.make_candidate()

    def make_checkout(self, notes, lock):
        shutil.rmtree(str(self.checkout), True)
        (self.checkout / 'release').mkdir(parents=True)
        git(self.checkout, 'init', '-q')
        if lock is not None:
            (self.checkout / 'Cargo.lock').write_bytes(lock)
        if notes is not None:
            (self.checkout / 'release/notes.md').write_bytes(notes)
        (self.checkout / 'README').write_text('x\n')
        git(self.checkout, 'add', '-A')
        git(self.checkout, 'commit', '-q', '-m', 'S')
        self.commit = git(self.checkout, 'rev-parse', 'HEAD')

    def make_candidate(self):
        folder = self.tmp / 'candidate'
        shutil.rmtree(str(folder), True)
        folder.mkdir()
        files = []
        for target in CANDIDATE.RELEASE_TARGETS:
            name = CANDIDATE.release_archive_name(V, target)
            data = ('archive of ' + target + '\n').encode()
            (folder / name).write_bytes(data)
            files.append({'name': name, 'sha256': sha(data), 'size': len(data)})
        (folder / CANDIDATE.SAMPLE_NAME).write_bytes(SAMPLE)
        files.append({'name': CANDIDATE.SAMPLE_NAME, 'sha256': sha(SAMPLE), 'size': len(SAMPLE)})
        manifest = CANDIDATE.manifest_bytes(files)
        (folder / 'SHA256SUMS').write_bytes(manifest)
        sources = [{'name': n, 'sha256': sha(d), 'size': len(d)} for n, d in sorted(CRATES.items())]
        self.record = {
            'schema': 3, 'repository': REPO, 'ref': 'refs/tags/candidate/v' + V, 'version': V, 'commit': self.commit,
            'run_id': RUN_ID, 'run_attempt': 1, 'gate_run_id': GATE_RUN_ID, 'build_run_id': BUILD_RUN_ID,
            'manifest_sha256': sha(manifest), 'artifacts': files,
            'builds': [{'target': t, 'artifact': {'id': 10 + i, 'name': 'a', 'digest': 'sha256:' + 'c' * 64, 'size': 1},
                        'receipt_sha256': 'd' * 64,
                        'fast_gate': {'passed': 5, 'failed': 0, 'ignored': 0, 'prerequisite_skipped': 0},
                        'sources': [dict(s) for s in sources]} for i, t in enumerate(CANDIDATE.RELEASE_TARGETS)],
            'sample': {'name': CANDIDATE.SAMPLE_NAME, 'source': CANDIDATE.SAMPLE_SOURCE, 'commit': self.commit,
                       'sha256': sha(SAMPLE), 'size': len(SAMPLE), 'freeze_sha256': 'e' * 64}}
        self.write_record()
        self.signature = self.tmp / 'signature' / 'SHA256SUMS.sig'
        self.signature.parent.mkdir(exist_ok=True)
        self.signature.write_bytes(b'-----BEGIN SSH SIGNATURE-----\nfake\n-----END SSH SIGNATURE-----\n')
        self.folder = folder
        self.summary = self.tmp / 'summary.md'
        self.assertEqual(CANDIDATE.load_release_candidate((folder / 'candidate.json').read_bytes()), self.record)

    def write_record(self):
        (self.tmp / 'candidate' / 'candidate.json').write_bytes(CANDIDATE.canonical(self.record))

    def args(self, **change):
        values = {'version': V, 'commit': self.commit, 'candidate': str(self.folder),
                  'signature': str(self.signature), 'source': str(self.checkout), 'summary': str(self.summary)}
        values.update(change)
        out = ['publish']
        for key in ('version', 'commit', 'candidate', 'signature', 'source', 'summary'):
            out += ['--' + key, values[key]]
        return out

    def run_script(self, fake=None, argv=None, environ=None, crates=None, crate_errors=None):
        fake = FakeGitHub(self) if fake is None else fake
        fetched = []

        def fetch(url, limit):
            fetched.append((url, limit))
            name = url.rsplit('/', 1)[1]
            if crate_errors and name in crate_errors:
                raise PUBLISH.Refusal(crate_errors[name])
            return (crates if crates is not None else CRATES)[name]
        env = {'GH_TOKEN': TOKEN, 'GITHUB_RUN_ID': str(RUN_ID + 1), 'GITHUB_RUN_ATTEMPT': '1',
               'GITHUB_SERVER_URL': 'https://github.com', 'GITHUB_REPOSITORY': REPO}
        env.update(environ or {})
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            code = PUBLISH.main(self.args() if argv is None else argv, env, fake, fetch)
        self.fetched = fetched
        return code, err.getvalue(), fake

    def refuses(self, reason, **kwargs):
        code, err, fake = self.run_script(**kwargs)
        self.assertEqual(code, 1, err)
        self.assertEqual(err.count('\n'), 1, err)
        self.assertTrue(err.startswith('release publish: '), err)
        self.assertIn(reason, err)
        self.assertNotIn(TOKEN, err)
        self.assertNotIn('DELETE', [m for m, _ in fake.log])
        return err, fake


class FakeGitHub:
    """The release API of one repository. Every request is logged as (method, 'host/path?query')."""

    def __init__(self, case, releases=(), tags=(), tag_endpoint=None):
        self.case = case
        self.log = []
        self.releases = [dict(r) for r in releases]
        self.tags = dict(tags)  # tag name -> ('commit' or 'tag', sha)
        self.tag_endpoint = tag_endpoint  # a release the tag endpoint returns, though the list omits it
        self.created = None
        self.stored = {}  # asset id -> (record, bytes)
        self.order = []
        self.fail_upload = None
        self.fail_message = None
        self.edit_assets = lambda assets: assets
        self.download_changes = {}
        self.final = {}
        self.latest_tag = 'v' + V
        self.tag_object = None
        self.annotated = False

    @property
    def writes(self):
        return [entry for entry in self.log if entry[0] in ('POST', 'PATCH', 'PUT', 'DELETE')]

    def reply(self, status, value):
        return status, json.dumps(value).encode()

    def call(self, method, url, body=None):
        assert url.startswith('https://' + API + '/'), url
        path = url[len('https://' + API):]
        self.log.append((method, API + path))
        base = '/repos/' + REPO
        if self.fail_message and method == 'GET' and path.startswith(base + '/releases?'):
            return self.reply(500, {'message': self.fail_message})
        if method == 'GET' and path == base + '/releases?per_page=100&page=1':
            return self.reply(200, self.releases)
        if method == 'GET' and path.startswith(base + '/releases?per_page=100&page='):
            return self.reply(200, [])
        if method == 'GET' and path == base + '/releases/tags/v' + V:
            found = [r for r in self.releases if r['tag_name'] == 'v' + V and not r['draft']]
            found = found or ([self.tag_endpoint] if self.tag_endpoint else [])
            return self.reply(200, found[0]) if found else self.reply(404, {'message': 'Not Found'})
        if method == 'GET' and path == base + '/git/ref/tags/v' + V:
            if self.created and not self.created['draft']:
                kind = 'tag' if self.annotated else 'commit'
                sha_value = self.tag_object or self.case.commit
                return self.reply(200, {'ref': 'refs/tags/v' + V, 'object': {'type': kind, 'sha': sha_value}})
            if 'v' + V in self.tags:
                kind, sha_value = self.tags['v' + V]
                return self.reply(200, {'ref': 'refs/tags/v' + V, 'object': {'type': kind, 'sha': sha_value}})
            return self.reply(404, {'message': 'Not Found'})
        if method == 'GET' and path.startswith(base + '/git/tags/'):
            return self.reply(200, {'object': {'type': 'commit', 'sha': self.case.commit}})
        if method == 'POST' and path == base + '/releases':
            sent = json.loads(body.decode('utf-8'))
            self.created = dict(sent, id=RELEASE_ID, assets=[], html_url='https://github.com/' + REPO
                                + '/releases/tag/untagged-abc', url='https://' + API + base + '/releases/' + str(RELEASE_ID))
            self.created.update(self.final.get('created', {}))
            return self.reply(201, self.created)
        if method == 'GET' and path == base + '/releases/%d/assets?per_page=100' % RELEASE_ID:
            return self.reply(200, self.edit_assets([dict(self.stored[i][0]) for i in self.order]))
        if method == 'PATCH' and path == base + '/releases/%d' % RELEASE_ID:
            sent = json.loads(body.decode('utf-8'))
            self.created.update(sent)
            self.created['draft'] = sent['draft'] or self.final.get('still_draft', False)
            self.created['html_url'] = 'https://github.com/' + REPO + '/releases/tag/v' + V
            return self.reply(200, self.created)
        if method == 'GET' and path == base + '/releases/%d' % RELEASE_ID:
            value = dict(self.created, assets=[dict(self.stored[i][0]) for i in self.order])
            return self.reply(200, value)
        if method == 'GET' and path == base + '/releases/latest':
            return self.reply(200, {'id': RELEASE_ID, 'tag_name': self.latest_tag})
        raise AssertionError('unexpected request ' + method + ' ' + path)

    def upload(self, url, asset):
        prefix = 'https://' + UPLOADS + '/repos/' + REPO + '/releases/%d/assets?name=' % RELEASE_ID
        assert url.startswith(prefix), url
        self.log.append(('POST', UPLOADS + url[len('https://' + UPLOADS):]))
        name = urllib.parse.unquote(url[len(prefix):])
        assert name == asset.name, (name, asset.name)
        if self.fail_upload is not None and len(self.order) == self.fail_upload:
            return 502, b'{"message": "Bad Gateway"}'
        data = asset.read()
        ident = 9000 + len(self.order)
        record = {'id': ident, 'name': name, 'size': len(data), 'state': 'uploaded', 'digest': 'sha256:' + sha(data)}
        self.stored[ident] = (record, data)
        self.order.append(ident)
        return 201, json.dumps(record).encode()

    def download(self, url):
        base = 'https://' + API + '/repos/' + REPO + '/releases/assets/'
        assert url.startswith(base), url
        ident = int(url[len(base):])
        self.log.append(('GET', API + url[len('https://' + API):]))
        data = self.stored[ident][1]
        return self.download_changes.get(self.stored[ident][0]['name'], data)


class Happy(Fixture):
    def test_the_exact_requests_of_one_release(self):
        code, err, fake = self.run_script()
        self.assertEqual((code, err), (0, ''))
        base = API + '/repos/' + REPO
        up = UPLOADS + '/repos/' + REPO + '/releases/%d/assets?name=' % RELEASE_ID
        self.assertEqual(fake.log, [
            ('GET', base + '/releases?per_page=100&page=1'),
            ('GET', base + '/releases/tags/v' + V),
            ('GET', base + '/git/ref/tags/v' + V),
            ('POST', base + '/releases'),
        ] + [('POST', up + name) for name in asset_names()] + [
            ('GET', base + '/releases/%d/assets?per_page=100' % RELEASE_ID),
            ('PATCH', base + '/releases/%d' % RELEASE_ID),
            ('GET', base + '/releases/%d' % RELEASE_ID),
            ('GET', base + '/git/ref/tags/v' + V),
            ('GET', base + '/releases/latest'),
        ])
        self.assertEqual(len(fake.writes), 1 + 8 + 1)
        self.assertEqual(len(asset_names()), 8)
        self.assertEqual(sorted(asset_names()), sorted(fake.stored[i][0]['name'] for i in fake.order))

    def test_the_draft_names_the_commit_the_notes_and_no_prerelease(self):
        code, err, fake = self.run_script()
        self.assertEqual(code, 0, err)
        self.assertEqual(fake.created['tag_name'], 'v' + V)
        self.assertEqual(fake.created['target_commitish'], self.commit)
        self.assertEqual(fake.created['name'], 'rdy ' + V)
        self.assertEqual(fake.created['body'], NOTES)
        self.assertIs(fake.created['draft'], False)  # the one PATCH published it
        sent = [e for e in fake.writes if e[1].endswith('/releases')]
        self.assertEqual(len(sent), 1)
        self.assertIs(fake.created['prerelease'], False)

    def test_the_create_and_the_publish_bodies_are_exact(self):
        bodies = []
        fake = FakeGitHub(self)
        original = fake.call

        def spy(method, url, body=None):
            if method in ('POST', 'PATCH'):
                bodies.append((method, json.loads(body.decode('utf-8'))))
            return original(method, url, body)
        fake.call = spy
        code, err, _ = self.run_script(fake=fake)
        self.assertEqual(code, 0, err)
        self.assertEqual(bodies, [
            ('POST', {'tag_name': 'v' + V, 'target_commitish': self.commit, 'name': 'rdy ' + V, 'body': NOTES,
                      'draft': True, 'prerelease': False}),
            ('PATCH', {'draft': False, 'make_latest': 'true'})])

    def test_each_asset_is_uploaded_from_the_candidate_bytes(self):
        code, err, fake = self.run_script()
        self.assertEqual(code, 0, err)
        by_name = {fake.stored[i][0]['name']: fake.stored[i][1] for i in fake.order}
        for name in [CANDIDATE.release_archive_name(V, t) for t in CANDIDATE.RELEASE_TARGETS] + ['SHA256SUMS']:
            self.assertEqual(by_name[name], (self.folder / name).read_bytes(), name)
        self.assertEqual(by_name['SHA256SUMS.sig'], self.signature.read_bytes())
        self.assertEqual(by_name[CANDIDATE.SAMPLE_NAME], SAMPLE)
        for name, data in CRATES.items():
            self.assertEqual(by_name[name], data)

    def test_the_crates_come_from_the_crates_io_cdn_with_a_size_bound(self):
        code, err, _ = self.run_script()
        self.assertEqual(code, 0, err)
        self.assertEqual(sorted(url for url, _ in self.fetched), [
            'https://static.crates.io/crates/imbl-sized-chunks/imbl-sized-chunks-0.2.0.crate',
            'https://static.crates.io/crates/imbl/imbl-7.0.2.crate'])
        for url, limit in self.fetched:
            self.assertEqual(limit, len(CRATES[url.rsplit('/', 1)[1]]))

    def test_the_summary_names_the_release_the_digests_and_the_run(self):
        code, err, fake = self.run_script()
        self.assertEqual(code, 0, err)
        text = self.summary.read_text()
        self.assertIn('https://github.com/' + REPO + '/releases/tag/v' + V, text)
        for name in asset_names():
            self.assertIn(name, text)
        for ident in fake.order:
            self.assertIn(fake.stored[ident][0]['digest'][len('sha256:'):], text)
        self.assertIn('https://github.com/' + REPO + '/actions/runs/%d' % (RUN_ID + 1), text)
        self.assertNotIn(TOKEN, text)

    def test_an_absent_digest_field_downloads_and_hashes_the_asset(self):
        fake = FakeGitHub(self)

        def drop(assets):
            for asset in assets:
                asset.pop('digest')
            return assets
        fake.edit_assets = drop
        code, err, fake = self.run_script(fake=fake)
        self.assertEqual(code, 0, err)
        downloads = [entry for entry in fake.log if '/releases/assets/' in entry[1]]
        self.assertEqual(len(downloads), 8)
        self.assertEqual(fake.writes[-1][0], 'PATCH')

    def test_an_annotated_tag_resolves_to_its_commit(self):
        fake = FakeGitHub(self)
        fake.annotated = True
        fake.tag_object = 'f' * 40
        code, err, fake = self.run_script(fake=fake)
        self.assertEqual(code, 0, err)
        self.assertIn(('GET', API + '/repos/' + REPO + '/git/tags/' + 'f' * 40), fake.log)


class RefusesBeforeAnyWrite(Fixture):
    def no_write(self, fake):
        self.assertEqual(fake.writes, [])
        self.assertIsNone(fake.created)

    def refuse_clean(self, reason, **kwargs):
        err, fake = self.refuses(reason, **kwargs)
        self.no_write(fake)
        return err, fake

    def release(self, **change):
        return dict({'id': 5, 'tag_name': 'v' + V, 'draft': False, 'name': 'rdy ' + V}, **change)

    def test_a_published_release_refuses(self):
        self.refuse_clean('release v' + V + ' exists', fake=FakeGitHub(self, releases=[self.release()]))

    def test_a_draft_in_the_list_refuses(self):
        # the tag endpoint does not show drafts: the list is what finds this one
        self.refuse_clean('release v' + V + ' exists', fake=FakeGitHub(self, releases=[self.release(draft=True)]))

    def test_a_release_that_only_the_tag_endpoint_shows_refuses(self):
        self.refuse_clean('release v' + V + ' exists', fake=FakeGitHub(self, tag_endpoint=self.release()))

    def test_other_releases_do_not_refuse(self):
        other = self.release(tag_name='v0.41.0')
        code, err, _ = self.run_script(fake=FakeGitHub(self, releases=[other]))
        self.assertEqual((code, err), (0, ''))

    def test_an_existing_tag_refuses(self):
        self.refuse_clean('tag v' + V + ' exists', fake=FakeGitHub(self, tags={'v' + V: ('commit', 'a' * 40)}))

    def test_an_unreadable_release_list_refuses(self):
        fake = FakeGitHub(self)
        fake.fail_message = 'oops ' + TOKEN
        self.refuse_clean('HTTP 500', fake=fake)

    def test_a_manifest_that_is_not_the_record_refuses(self):
        (self.folder / 'SHA256SUMS').write_bytes((self.folder / 'SHA256SUMS').read_bytes() + b'\n')
        self.refuse_clean('SHA256SUMS')
        self.assertEqual(self.fetched, [])

    def test_an_archive_that_is_not_its_manifest_line_refuses(self):
        name = CANDIDATE.release_archive_name(V, CANDIDATE.RELEASE_TARGETS[1])
        (self.folder / name).write_bytes(b'another archive\n')
        self.refuse_clean(name)
        self.assertEqual(self.fetched, [])

    def test_a_size_that_is_not_its_manifest_size_refuses(self):
        name = CANDIDATE.release_archive_name(V, CANDIDATE.RELEASE_TARGETS[0])
        (self.folder / name).write_bytes((self.folder / name).read_bytes() + b'x')
        self.refuse_clean(name)

    def test_a_sample_that_is_not_its_manifest_line_refuses(self):
        (self.folder / CANDIDATE.SAMPLE_NAME).write_bytes(b'another sample\n')
        self.refuse_clean(CANDIDATE.SAMPLE_NAME)

    def test_a_missing_archive_refuses(self):
        (self.folder / CANDIDATE.release_archive_name(V, CANDIDATE.RELEASE_TARGETS[2])).unlink()
        self.refuse_clean('x86_64-unknown-linux-gnu')

    def test_a_file_that_the_record_does_not_name_refuses(self):
        (self.folder / 'extra.txt').write_bytes(b'x')
        self.refuse_clean('extra.txt')

    def test_a_missing_record_refuses(self):
        (self.folder / 'candidate.json').unlink()
        self.refuse_clean('candidate.json')

    def test_a_record_for_another_version_refuses(self):
        self.refuse_clean('version', argv=self.args(version='0.43.0'))

    def test_a_record_for_another_commit_refuses(self):
        self.refuse_clean('commit', argv=self.args(commit='b' * 40))

    def test_a_record_for_another_ref_refuses(self):
        self.record['ref'] = 'refs/tags/candidate/v0.43.0'
        self.write_record()
        self.refuse_clean('candidate record')

    def test_a_record_that_is_not_the_one_released_schema_refuses(self):
        self.record['schema'] = 1
        self.write_record()
        self.refuse_clean('candidate record')

    def test_a_sample_free_candidate_refuses(self):
        # the release has eight assets: a candidate without the frozen sample is not that release
        self.record['artifacts'] = self.record['artifacts'][:3]
        del self.record['sample']
        self.record['manifest_sha256'] = sha(CANDIDATE.manifest_bytes(self.record['artifacts']))
        (self.folder / 'SHA256SUMS').write_bytes(CANDIDATE.manifest_bytes(self.record['artifacts']))
        (self.folder / CANDIDATE.SAMPLE_NAME).unlink()
        self.write_record()
        self.refuse_clean(CANDIDATE.SAMPLE_NAME)

    def test_builds_with_different_source_crates_refuse(self):
        self.record['builds'][1]['sources'][0]['sha256'] = 'a' * 64
        self.write_record()
        self.refuse_clean('exactly two source crates')
        self.assertEqual(self.fetched, [])

    def test_one_source_crate_refuses(self):
        for build in self.record['builds']:
            build['sources'] = build['sources'][:1]
        self.write_record()
        self.refuse_clean('exactly two source crates')

    def test_three_source_crates_refuse(self):
        for build in self.record['builds']:
            build['sources'].append({'name': 'third-1.0.0.crate', 'sha256': 'a' * 64, 'size': 5})
        self.write_record()
        self.refuse_clean('exactly two source crates')

    def test_a_fetched_crate_with_another_digest_refuses(self):
        crates = dict(CRATES, **{'imbl-7.0.2.crate': b'another crate of the same size'[:len(CRATES['imbl-7.0.2.crate'])]})
        self.assertEqual(len(crates['imbl-7.0.2.crate']), len(CRATES['imbl-7.0.2.crate']))
        self.refuse_clean('imbl-7.0.2.crate', crates=crates)

    def test_a_fetched_crate_with_another_size_refuses(self):
        crates = dict(CRATES, **{'imbl-sized-chunks-0.2.0.crate': CRATES['imbl-sized-chunks-0.2.0.crate'] + b'x'})
        self.refuse_clean('imbl-sized-chunks-0.2.0.crate', crates=crates)

    def test_a_crate_that_cannot_be_fetched_refuses(self):
        self.refuse_clean('the crate service said no', crate_errors={'imbl-7.0.2.crate': 'the crate service said no'})

    def test_a_crate_that_is_not_the_locked_checksum_refuses(self):
        lock = cargo_lock({'imbl-7.0.2.crate': 'a' * 64, 'imbl-sized-chunks-0.2.0.crate': sha(
            CRATES['imbl-sized-chunks-0.2.0.crate'])})
        self.make_checkout(NOTES.encode(), lock)
        self.make_candidate()
        self.refuse_clean('imbl-7.0.2.crate is not in Cargo.lock')
        self.assertEqual(self.fetched, [])

    def test_a_crate_missing_from_cargo_lock_refuses(self):
        self.make_checkout(NOTES.encode(), cargo_lock({'imbl-7.0.2.crate': sha(CRATES['imbl-7.0.2.crate'])}))
        self.make_candidate()
        self.refuse_clean('imbl-sized-chunks-0.2.0.crate is not in Cargo.lock')

    def test_a_missing_cargo_lock_refuses(self):
        self.make_checkout(NOTES.encode(), None)
        self.make_candidate()
        self.refuse_clean('Cargo.lock')

    def test_missing_notes_refuse(self):
        self.make_checkout(None, cargo_lock({n: sha(d) for n, d in CRATES.items()}))
        self.make_candidate()
        self.refuse_clean('release/notes.md')

    def test_notes_that_are_not_utf8_refuse(self):
        self.make_checkout(b'caf\xe9\n', cargo_lock({n: sha(d) for n, d in CRATES.items()}))
        self.make_candidate()
        self.refuse_clean('release/notes.md is not UTF-8')

    def test_a_missing_signature_refuses(self):
        self.signature.unlink()
        self.refuse_clean('signature')

    def test_a_missing_token_refuses_before_any_request(self):
        fake = FakeGitHub(self)
        code, err, _ = self.run_script(fake=fake, environ={'GH_TOKEN': ''})
        self.assertEqual(code, 1)
        self.assertIn('release publish: GH_TOKEN is not set', err)
        self.assertEqual(fake.log, [])

    def test_a_bad_version_or_commit_is_a_usage_error(self):
        for argv in (self.args(version='1.0'), self.args(commit='abc'), ['publish'], []):
            with self.subTest(argv=argv):
                with contextlib.redirect_stderr(io.StringIO()):
                    with self.assertRaises(SystemExit) as caught:
                        PUBLISH.main(argv, {'GH_TOKEN': TOKEN}, FakeGitHub(self), lambda url, limit: b'')
                self.assertEqual(caught.exception.code, 2)


class RefusesBeforePublishing(Fixture):
    """The draft exists: nothing else is written, and nothing is deleted or replaced."""

    def stops_at_draft(self, reason, fake):
        err, fake = self.refuses(reason, fake=fake)
        methods = [m for m, _ in fake.log]
        self.assertEqual(methods.count('PATCH'), 0)
        self.assertNotIn('DELETE', methods)
        self.assertNotIn('PUT', methods)
        self.assertEqual(sum(1 for m, p in fake.log if m == 'POST' and p.endswith('/releases')), 1)
        self.assertTrue(fake.created['draft'])
        self.assertFalse(self.summary.read_text().strip() == '')
        self.assertIn('draft', self.summary.read_text())
        return fake

    def test_a_missing_asset_in_the_readback_stops(self):
        fake = FakeGitHub(self)
        fake.edit_assets = lambda assets: assets[:-1]
        self.stops_at_draft('imbl-sized-chunks-0.2.0.crate', fake)

    def test_an_extra_asset_in_the_readback_stops(self):
        fake = FakeGitHub(self)
        fake.edit_assets = lambda assets: assets + [dict(assets[0], id=1, name='extra.bin')]
        self.stops_at_draft('extra.bin', fake)

    def test_a_duplicate_asset_in_the_readback_stops(self):
        fake = FakeGitHub(self)
        fake.edit_assets = lambda assets: assets + [dict(assets[0], id=1)]
        self.stops_at_draft(CANDIDATE.release_archive_name(V, CANDIDATE.RELEASE_TARGETS[0]), fake)

    def test_a_size_that_differs_in_the_readback_stops(self):
        fake = FakeGitHub(self)

        def edit(assets):
            assets[2]['size'] += 1
            return assets
        fake.edit_assets = edit
        self.stops_at_draft(CANDIDATE.release_archive_name(V, CANDIDATE.RELEASE_TARGETS[2]), fake)

    def test_a_digest_that_differs_in_the_readback_stops(self):
        fake = FakeGitHub(self)

        def edit(assets):
            assets[3]['digest'] = 'sha256:' + '0' * 64
            return assets
        fake.edit_assets = edit
        self.stops_at_draft(CANDIDATE.SAMPLE_NAME, fake)

    def test_a_digest_of_another_kind_in_the_readback_stops(self):
        fake = FakeGitHub(self)

        def edit(assets):
            assets[0]['digest'] = 'md5:' + '0' * 32
            return assets
        fake.edit_assets = edit
        self.stops_at_draft('digest', fake)

    def test_an_asset_that_is_not_uploaded_stops(self):
        fake = FakeGitHub(self)

        def edit(assets):
            assets[4]['state'] = 'starter'
            return assets
        fake.edit_assets = edit
        self.stops_at_draft('SHA256SUMS', fake)

    def test_a_downloaded_asset_that_differs_stops(self):
        fake = FakeGitHub(self)

        def drop(assets):
            for asset in assets:
                asset.pop('digest')
            return assets
        fake.edit_assets = drop
        fake.download_changes = {'SHA256SUMS': b'other bytes'}
        self.stops_at_draft('SHA256SUMS', fake)

    def test_a_failed_upload_stops_the_rest(self):
        fake = FakeGitHub(self)
        fake.fail_upload = 2
        fake = self.stops_at_draft('HTTP 502', fake)
        uploads = [e for e in fake.log if e[1].startswith(UPLOADS)]
        self.assertEqual(len(uploads), 3)

    def test_a_create_reply_that_is_not_a_draft_stops(self):
        fake = FakeGitHub(self)
        fake.final['created'] = {'draft': False}
        err, fake = self.refuses('not a draft', fake=fake)
        self.assertEqual([m for m, _ in fake.writes], ['POST'])

    def test_the_token_never_reaches_the_output(self):
        fake = FakeGitHub(self)
        fake.fail_upload = 0
        err, fake = self.refuses('HTTP 502', fake=fake)
        self.assertNotIn(TOKEN, self.summary.read_text())


class RefusesAfterPublishing(Fixture):
    def final_refusal(self, reason, fake):
        err, fake = self.refuses(reason, fake=fake)
        self.assertEqual([m for m, _ in fake.writes].count('PATCH'), 1)
        self.assertIn('published', err)

    def test_a_release_that_is_still_a_draft_refuses(self):
        fake = FakeGitHub(self)
        fake.final['still_draft'] = True
        self.final_refusal('still a draft', fake)

    def test_a_tag_that_is_not_at_the_commit_refuses(self):
        fake = FakeGitHub(self)
        fake.tag_object = 'b' * 40
        self.final_refusal('tag v' + V + ' is not at ' + self.commit, fake)

    def test_a_latest_release_that_is_not_this_one_refuses(self):
        fake = FakeGitHub(self)
        fake.latest_tag = 'v0.99.0'
        self.final_refusal('latest release is v0.99.0', fake)


class Transport(unittest.TestCase):
    def test_api_calls_go_to_the_two_github_hosts_only(self):
        for url in ('https://api.github.com/repos/' + REPO + '/releases',
                    'https://uploads.github.com/repos/' + REPO + '/releases/1/assets?name=a'):
            self.assertTrue(PUBLISH.api_url_ok(url), url)
        for url in ('http://api.github.com/repos/x', 'https://api.github.com.evil.test/x', 'https://evil.test/x',
                    'https://api.github.com@evil.test/x', 'https://user@api.github.com/x', 'ftp://api.github.com/x'):
            self.assertFalse(PUBLISH.api_url_ok(url), url)

    def test_a_crate_may_follow_a_redirect_to_an_https_host_only(self):
        self.assertTrue(PUBLISH.crate_redirect_ok('https://cdn.example.net/crates/x.crate'))
        for url in ('http://cdn.example.net/x.crate', 'file:///etc/passwd', 'ftp://cdn.example.net/x', ''):
            self.assertFalse(PUBLISH.crate_redirect_ok(url), url)

    def test_the_crate_url_is_the_crates_io_cdn_path(self):
        self.assertEqual(PUBLISH.crate_url('imbl-sized-chunks', '0.2.0'),
                         'https://static.crates.io/crates/imbl-sized-chunks/imbl-sized-chunks-0.2.0.crate')

    def test_the_script_runs_isolated_and_names_its_usage(self):
        done = subprocess.run([sys.executable, '-I', '-B', str(ROOT / 'scripts/ci/release_publish.py'), 'publish'],
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.assertEqual(done.returncode, 2)
        self.assertIn(b'--version', done.stderr)

    def test_the_script_has_no_delete_and_no_third_party_import(self):
        source = (ROOT / 'scripts/ci/release_publish.py').read_text()
        self.assertNotIn('DELETE', source)
        self.assertNotIn('--clobber', source)
        for line in source.splitlines():
            if line.startswith('import ') or line.startswith('from '):
                module = line.split()[1].split('.')[0]
                self.assertTrue(module == 'candidate' or stdlib_module(module), line)

    def test_the_standard_library_check_refuses_a_third_party_module(self):
        # yaml is the test-only PyYAML in site-packages; the path check runs on every version
        for check in (stdlib_module, stdlib_module_by_path):
            for name in ('json', 'sys', 'urllib', 'argparse'):
                self.assertTrue(check(name), (check.__name__, name))
            for name in ('yaml', 'candidate', 'no_such_module_fac1161'):
                self.assertFalse(check(name), (check.__name__, name))


def stdlib_module(name):
    """Whether `name` is a standard library module. sys.stdlib_module_names is Python 3.10 and later."""
    names = getattr(sys, 'stdlib_module_names', None)
    return name in names if names is not None else stdlib_module_by_path(name)


def stdlib_module_by_path(name):
    """Python 3.9: a module is standard when it is built in or found in the standard library directory,
    outside site-packages."""
    if name in sys.builtin_module_names:
        return True
    spec = importlib.util.find_spec(name)
    if spec is None or not spec.origin:
        return False
    if spec.origin == 'frozen':
        return True
    origin = os.path.realpath(spec.origin)
    paths = sysconfig.get_paths()
    stdlib = os.path.realpath(paths['stdlib'])
    sites = {os.path.realpath(paths[key]) for key in ('purelib', 'platlib')}
    return (origin.startswith(stdlib + os.sep)
            and not any(origin.startswith(site + os.sep) for site in sites))


if __name__ == '__main__':
    unittest.main()
