#!/usr/bin/python3
"""Publish one release from the candidate run: one draft at S with the eight assets, then publish it as latest.

  release_publish.py publish --version <V> --commit <S> --candidate <dir> --signature <file>
                             --source <checkout of S> --summary <file>

The token (the publisher App's, contents: write) comes in the environment variable GH_TOKEN.

The order is fixed. Nothing is written until every check passed:
  1. the candidate folder and its record: version, commit, ref, manifest digest, each file's sha256 and size;
  2. both source crates, fetched from the crates.io CDN and checked against the record and Cargo.lock at S;
  3. release/notes.md at S;
  4. no release with tag v<V> (a draft too) and no tag v<V> in the repository.
Then it makes one draft at S named `rdy <V>` with the notes as its body, uploads the eight assets, reads the asset
list back (name, size, digest), publishes the draft as the latest release, and reads the release back.

It never deletes or replaces a release, a tag or an asset. A failure after the draft exists leaves the draft where
it is; a rerun then refuses because the release exists, and a person checks the draft and publishes or deletes it.

Each failure is one `release publish: <reason>` line on stderr and exit 1; bad arguments exit 2. Standard library
only; the candidate checks come from scripts/release/candidate.py, read only.
"""
import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import re
import stat
import sys
import urllib.error
import urllib.parse
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'release'))
import candidate as cand  # noqa: E402

REPO = cand.REPOSITORY
API = 'https://api.github.com'
UPLOADS = 'https://uploads.github.com'
HOSTS = ('api.github.com', 'uploads.github.com')
CRATE_BASE = 'https://static.crates.io/crates/'
CRATE_COUNT = 2
CRATE_MAX = 64 * cand.MIB
NOTES_MAX = 125000          # GitHub's limit on a release body, in characters
NOTES_BYTES = 1 * cand.MIB
LOCK_MAX = 16 * cand.MIB
SIGNATURE_MAX = 16 * cand.KIB
API_MAX = 64 * cand.MIB
REDIRECTS_MAX = 3
PAGES_MAX = 50
SIGNATURE_NAME = 'SHA256SUMS.sig'
MANIFEST_NAME = 'SHA256SUMS'
RECORD_NAME = 'candidate.json'
USER_AGENT = 'rdy-release-publish'
DIGEST_RE = re.compile(r'sha256:([0-9a-f]{64})')
RUN_RE = re.compile(r'[0-9]{1,19}')
SERVER_RE = re.compile(r'https://[A-Za-z0-9.-]+')


class Refusal(Exception):
    """A refusal; its text follows `release publish: ` on stderr."""


class Asset(object):
    """One file to upload: its name, size and sha256, from a path or from bytes."""

    def __init__(self, name, size, sha256, path=None, data=None):
        self.name, self.size, self.sha256, self.path, self.data = name, size, sha256, path, data

    def read(self):
        if self.data is not None:
            return self.data
        with open(str(self.path), 'rb') as handle:
            return handle.read()

    def open(self):
        if self.data is not None:
            return io.BytesIO(self.data)
        return open(str(self.path), 'rb')


def sha(data):
    return hashlib.sha256(data).hexdigest()


# ---------------------------------------------------------------------------------------------
# Hosts and the real transport
# ---------------------------------------------------------------------------------------------

def api_url_ok(url):
    """An API call goes to api.github.com or uploads.github.com over https, with no credential in the URL."""
    try:
        parts = urllib.parse.urlsplit(url)
        return (parts.scheme == 'https' and parts.hostname in HOSTS and parts.username is None
                and parts.password is None and parts.port is None)
    except ValueError:
        return False


def crate_redirect_ok(url):
    """The crate fetch follows a redirect to an https host, and nowhere else."""
    try:
        parts = urllib.parse.urlsplit(url or '')
        return parts.scheme == 'https' and bool(parts.hostname) and parts.username is None and parts.password is None
    except ValueError:
        return False


def crate_url(name, version):
    return CRATE_BASE + name + '/' + name + '-' + version + '.crate'


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def _read(reply, limit):
    data = reply.read(limit + 1)
    if len(data) > limit:
        raise Refusal('a reply is larger than ' + str(limit) + ' bytes')
    return data


def fetch_public(url, limit):
    """GET `url` with no credential, following at most REDIRECTS_MAX redirects, each to an https host."""
    opener = urllib.request.build_opener(_NoRedirect)
    for _ in range(REDIRECTS_MAX + 1):
        if not crate_redirect_ok(url):
            raise Refusal('a download was sent to a host that is not https')
        request = urllib.request.Request(url, headers={'User-Agent': USER_AGENT})
        try:
            with opener.open(request, timeout=120) as reply:
                return _read(reply, limit)
        except urllib.error.HTTPError as error:
            location = error.headers.get('Location') if error.code in (301, 302, 303, 307, 308) else None
            error.close()
            if location is None:
                raise Refusal('a download failed: HTTP ' + str(error.code))
            url = urllib.parse.urljoin(url, location)
        except (urllib.error.URLError, OSError):
            raise Refusal('a download failed')
    raise Refusal('a download was redirected too many times')


def fetch_crate(url, limit):
    """The bytes of one crate, at most `limit` of them."""
    return fetch_public(url, limit)


class Urllib(object):
    """The GitHub transport. It never follows a redirect on an API call, and sends the token to the two GitHub
    API hosts only."""

    def __init__(self, token):
        self.token = token
        self.opener = urllib.request.build_opener(_NoRedirect)

    def _request(self, method, url, data, headers):
        if not api_url_ok(url):
            raise Refusal('a request was aimed at a host that is not GitHub')
        request = urllib.request.Request(url, data=data, method=method)
        request.add_header('Authorization', 'Bearer ' + self.token)
        request.add_header('Accept', 'application/vnd.github+json')
        request.add_header('X-GitHub-Api-Version', '2022-11-28')
        request.add_header('User-Agent', USER_AGENT)
        for key, value in headers.items():
            request.add_header(key, value)
        return request

    def _send(self, request, timeout):
        try:
            with self.opener.open(request, timeout=timeout) as reply:
                return reply.status, _read(reply, API_MAX)
        except urllib.error.HTTPError as error:
            try:
                return error.code, _read(error, API_MAX)
            finally:
                error.close()
        except (urllib.error.URLError, OSError):
            raise Refusal('a request to GitHub failed')

    def call(self, method, url, body=None):
        headers = {} if body is None else {'Content-Type': 'application/json'}
        return self._send(self._request(method, url, body, headers), 60)

    def upload(self, url, asset):
        headers = {'Content-Type': 'application/octet-stream', 'Content-Length': str(asset.size)}
        with asset.open() as handle:
            return self._send(self._request('POST', url, handle, headers), 600)

    def download(self, url, limit=cand.ARCHIVE_MAX):
        """An asset's bytes through the API. GitHub answers with a redirect to signed storage; that second request
        carries no credential."""
        request = self._request('GET', url, None, {'Accept': 'application/octet-stream'})
        try:
            with self.opener.open(request, timeout=600) as reply:
                return _read(reply, limit)
        except urllib.error.HTTPError as error:
            location = error.headers.get('Location') if error.code in (301, 302, 303, 307, 308) else None
            error.close()
            if location is None:
                raise Refusal('an asset download failed: HTTP ' + str(error.code))
        except (urllib.error.URLError, OSError):
            raise Refusal('an asset download failed')
        return fetch_public(urllib.parse.urljoin(url, location), limit)


# ---------------------------------------------------------------------------------------------
# The checks before any write
# ---------------------------------------------------------------------------------------------

def regular(path, what, limit):
    """The bytes of a regular file of at most `limit` bytes."""
    try:
        info = os.lstat(str(path))
    except OSError:
        raise Refusal('the candidate folder has no ' + what)
    if not stat.S_ISREG(info.st_mode):
        raise Refusal(what + ' is not a regular file')
    if info.st_size > limit:
        raise Refusal(what + ' is larger than ' + str(limit) + ' bytes')
    try:
        with open(str(path), 'rb') as handle:
            return handle.read(limit + 1)
    except OSError:
        raise Refusal(what + ' cannot be read')


def read_candidate(folder, version, commit):
    """The checked record and the archives and sample to upload, in manifest order."""
    folder = Path(folder)
    raw = regular(folder / RECORD_NAME, RECORD_NAME, cand.RECORD_MAX)
    try:
        record = cand.load_release_candidate(raw)
    except cand.ControllerError as error:
        raise Refusal(str(error))
    if record['version'] != version:
        raise Refusal('the candidate record is for version ' + record['version'] + ', not ' + version)
    if record['commit'] != commit:
        raise Refusal('the candidate record is for commit ' + record['commit'] + ', not ' + commit)
    if record['ref'] != 'refs/tags/candidate/v' + version:
        raise Refusal('the candidate record is for ref ' + record['ref'])
    files = record['artifacts']
    names = [entry['name'] for entry in files]
    if cand.SAMPLE_NAME not in names:
        raise Refusal('the candidate has no ' + cand.SAMPLE_NAME)
    try:
        present = set(os.listdir(str(folder)))
    except OSError:
        raise Refusal('the candidate folder cannot be read')
    expected = set(names) | {MANIFEST_NAME, RECORD_NAME}
    for name in sorted(present - expected):
        raise Refusal('the candidate folder holds ' + name + ', which the record does not name')
    for name in sorted(expected - present):
        raise Refusal('the candidate folder has no ' + name)
    manifest = regular(folder / MANIFEST_NAME, MANIFEST_NAME, cand.MANIFEST_MAX)
    if sha(manifest) != record['manifest_sha256'] or manifest != cand.manifest_bytes(files):
        raise Refusal(MANIFEST_NAME + ' is not the manifest of the candidate record')
    assets = []
    for entry in files:
        path = folder / entry['name']
        if os.path.islink(str(path)) or not os.path.isfile(str(path)):
            raise Refusal(entry['name'] + ' is not a regular file')
        try:
            digest, size = cand.sha256_file(path, cand.ARCHIVE_MAX)
        except cand.ControllerError as error:
            raise Refusal(str(error))
        except OSError:
            raise Refusal(entry['name'] + ' cannot be read')
        if (digest, size) != (entry['sha256'], entry['size']):
            raise Refusal(entry['name'] + ' is not its line of the manifest')
        assets.append(Asset(entry['name'], size, digest, path=path))
    assets.append(Asset(MANIFEST_NAME, len(manifest), sha(manifest), data=manifest))
    return record, assets


def read_signature(path):
    data = regular(path, 'signature file', SIGNATURE_MAX)
    if not data:
        raise Refusal('the signature file is empty')
    return Asset(SIGNATURE_NAME, len(data), sha(data), data=data)


def source_entries(record):
    """The two source crates that both builds name: name -> (sha256, size)."""
    lists = [build['sources'] for build in record['builds']]
    wrong = Refusal('the builds do not name exactly two source crates')
    if not (lists and all(entry == lists[0] for entry in lists) and isinstance(lists[0], list)
            and len(lists[0]) == CRATE_COUNT):
        raise wrong
    found = {}
    for entry in lists[0]:
        if not (isinstance(entry, dict) and sorted(entry) == ['name', 'sha256', 'size']
                and isinstance(entry['name'], str) and cand.SOURCE_NAME_RE.fullmatch(entry['name'])
                and isinstance(entry['sha256'], str) and cand.SHA256_RE.fullmatch(entry['sha256'])
                and cand.is_int(entry['size'], 1) and entry['size'] <= CRATE_MAX):
            raise wrong
        found[entry['name']] = (entry['sha256'], entry['size'])
    if len(found) != CRATE_COUNT:
        raise wrong
    return found


def locked_crates(data):
    """<name>-<version>.crate -> (name, version, checksum), from Cargo.lock's own [[package]] entries."""
    found = {}
    for block in data.decode('utf-8', 'replace').split('[[package]]')[1:]:
        fields = dict(re.findall(r'^(name|version|checksum) = "([^"\n]*)"$', block, re.M))
        if {'name', 'version', 'checksum'} <= set(fields):
            found[fields['name'] + '-' + fields['version'] + '.crate'] = (
                fields['name'], fields['version'], fields['checksum'])
    return found


def at_commit(source, commit, path, limit, what):
    """A file of the checkout's git history at S, or a refusal."""
    try:
        status, out = cand.git(str(source), 'show', commit + ':' + path, cap=limit)
    except cand.ControllerError:
        raise Refusal(what + ' cannot be read at ' + commit)
    if status != 0:
        raise Refusal(what + ' is missing at ' + commit)
    return out


def source_crates(record, source, commit, fetch):
    """Both source crates, fetched and checked against the record and Cargo.lock at S."""
    entries = source_entries(record)
    locked = locked_crates(at_commit(source, commit, 'Cargo.lock', LOCK_MAX, 'Cargo.lock'))
    for name, (digest, _) in sorted(entries.items()):
        if name not in locked or locked[name][2] != digest:
            raise Refusal('the source crate ' + name + ' is not in Cargo.lock at ' + commit)
    assets = []
    for name, (digest, size) in sorted(entries.items()):
        data = fetch(crate_url(locked[name][0], locked[name][1]), size)
        if len(data) != size or sha(data) != digest:
            raise Refusal('the source crate ' + name + ' is not the crate of the candidate record')
        assets.append(Asset(name, size, digest, data=data))
    return assets


def read_notes(source, commit):
    data = at_commit(source, commit, 'release/notes.md', NOTES_BYTES, 'release/notes.md')
    try:
        notes = data.decode('utf-8')
    except UnicodeDecodeError:
        raise Refusal('release/notes.md is not UTF-8')
    if len(notes) > NOTES_MAX:
        raise Refusal('release/notes.md is longer than ' + str(NOTES_MAX) + ' characters')
    return notes


# ---------------------------------------------------------------------------------------------
# GitHub
# ---------------------------------------------------------------------------------------------

def message_of(data):
    try:
        value = json.loads(data.decode('utf-8'))
        text = value.get('message') if isinstance(value, dict) else None
    except (ValueError, UnicodeDecodeError, AttributeError):
        text = None
    return ': ' + ' '.join(text.split())[:160] if isinstance(text, str) and text.strip() else ''


class Api(object):
    def __init__(self, transport):
        self.transport = transport

    def call(self, method, path, body=None, ok=(200,), host=API):
        data = None if body is None else json.dumps(body, sort_keys=True).encode('utf-8')
        status, reply = self.transport.call(method, host + path, data)
        return self.read(method, path, status, reply, ok)

    def read(self, method, path, status, reply, ok):
        if status not in ok:
            raise Refusal(method + ' ' + path.split('?')[0] + ' failed: HTTP ' + str(status) + message_of(reply))
        try:
            return status, json.loads(reply.decode('utf-8'))
        except (ValueError, UnicodeDecodeError):
            raise Refusal(method + ' ' + path.split('?')[0] + ' answered with unreadable JSON')


def check_absent(api, version):
    """No release with this tag (the list shows drafts) and no tag in the repository."""
    tag = 'v' + version
    base = '/repos/' + REPO
    page = 1
    while True:
        _, listed = api.call('GET', base + '/releases?per_page=100&page=' + str(page))
        if not isinstance(listed, list):
            raise Refusal('the release list is not a list')
        for release in listed:
            if isinstance(release, dict) and release.get('tag_name') == tag:
                raise Refusal('release ' + tag + ' exists' + (' as a draft' if release.get('draft') else ''))
        if len(listed) < 100:
            break
        page += 1
        if page > PAGES_MAX:
            raise Refusal('the release list is longer than ' + str(PAGES_MAX) + ' pages')
    status, _ = api.call('GET', base + '/releases/tags/' + tag, ok=(200, 404))
    if status == 200:
        raise Refusal('release ' + tag + ' exists')
    status, _ = api.call('GET', base + '/git/ref/tags/' + tag, ok=(200, 404))
    if status == 200:
        raise Refusal('tag ' + tag + ' exists')


def normal(text):
    return text.replace('\r\n', '\n').rstrip()


def create_draft(api, version, commit, notes):
    tag = 'v' + version
    body = {'tag_name': tag, 'target_commitish': commit, 'name': 'rdy ' + version, 'body': notes, 'draft': True,
            'prerelease': False}
    _, release = api.call('POST', '/repos/' + REPO + '/releases', body, ok=(201,))
    if not (isinstance(release, dict) and cand.is_int(release.get('id'), 1)):
        raise Refusal('GitHub did not name the new release')
    return release


def check_draft(release, version, notes):
    tag = 'v' + version
    if release.get('draft') is not True:
        raise Refusal('the new release is not a draft')
    if release.get('tag_name') != tag or release.get('name') != 'rdy ' + version or release.get('prerelease') is not False:
        raise Refusal('the new release is not named ' + tag)
    if not isinstance(release.get('body'), str) or normal(release['body']) != normal(notes):
        raise Refusal('the new release does not hold release/notes.md')


def upload_all(api, release_id, assets):
    for asset in assets:
        path = '/repos/' + REPO + '/releases/' + str(release_id) + '/assets?name=' + urllib.parse.quote(asset.name, safe='')
        status, reply = api.transport.upload(UPLOADS + path, asset)
        if status != 201:
            raise Refusal('the upload of ' + asset.name + ' failed: HTTP ' + str(status) + message_of(reply))
        try:
            made = json.loads(reply.decode('utf-8'))
        except (ValueError, UnicodeDecodeError):
            raise Refusal('the upload of ' + asset.name + ' answered with unreadable JSON')
        if not (isinstance(made, dict) and made.get('name') == asset.name and made.get('size') == asset.size):
            raise Refusal('the upload of ' + asset.name + ' is not that asset')


def check_assets(api, listed, wants, fetch_bytes, uploaded=True):
    """The asset list is exactly the wanted names, each with its size and sha256 (and uploaded, once uploaded)."""
    if not isinstance(listed, list):
        raise Refusal('the asset list is not a list')
    seen = set()
    for entry in listed:
        name = entry.get('name') if isinstance(entry, dict) else None
        if name not in wants:
            raise Refusal('the release holds extra asset ' + str(name))
        if name in seen:
            raise Refusal('asset ' + name + ' is listed twice')
        seen.add(name)
        want = wants[name]
        if entry.get('size') != want.size:
            raise Refusal('asset ' + name + ' has another size than the candidate')
        if uploaded and entry.get('state') != 'uploaded':
            raise Refusal('asset ' + name + ' is not uploaded')
        if fetch_bytes is None:
            continue
        digest = entry.get('digest')
        if isinstance(digest, str):
            match = DIGEST_RE.fullmatch(digest)
            if not match:
                raise Refusal('asset ' + name + ' has a digest that is not sha256')
            got = match.group(1)
        elif digest is None:
            data = fetch_bytes(entry)
            if len(data) != want.size:
                raise Refusal('asset ' + name + ' downloads with another size than the candidate')
            got = sha(data)
        else:
            raise Refusal('asset ' + name + ' has a digest that is not sha256')
        if got != want.sha256:
            raise Refusal('asset ' + name + ' has another digest than the candidate')
    for name in sorted(set(wants) - seen):
        raise Refusal('asset ' + name + ' is missing from the release')


def read_back_assets(api, release_id, wants):
    _, listed = api.call('GET', '/repos/' + REPO + '/releases/' + str(release_id) + '/assets?per_page=100')

    def download(entry):
        if not cand.is_int(entry.get('id'), 1):
            raise Refusal('asset ' + str(entry.get('name')) + ' has no id')
        return api.transport.download(API + '/repos/' + REPO + '/releases/assets/' + str(entry['id']))
    check_assets(api, listed, wants, download)


def tag_commit(api, tag):
    base = '/repos/' + REPO
    _, ref = api.call('GET', base + '/git/ref/tags/' + tag)
    target = ref.get('object') if isinstance(ref, dict) else None
    if not (isinstance(target, dict) and isinstance(target.get('sha'), str)):
        raise Refusal('tag ' + tag + ' is unreadable')
    if target.get('type') == 'tag':
        _, annotated = api.call('GET', base + '/git/tags/' + target['sha'])
        target = annotated.get('object') if isinstance(annotated, dict) else None
        if not (isinstance(target, dict) and isinstance(target.get('sha'), str)):
            raise Refusal('tag ' + tag + ' is unreadable')
    if target.get('type') != 'commit':
        raise Refusal('tag ' + tag + ' is not a commit')
    return target['sha']


def read_back_published(api, release_id, version, commit, wants):
    tag = 'v' + version
    _, release = api.call('GET', '/repos/' + REPO + '/releases/' + str(release_id))
    if not isinstance(release, dict):
        raise Refusal('the release is unreadable')
    if release.get('draft') is not False:
        raise Refusal('the release is still a draft')
    if release.get('tag_name') != tag or release.get('prerelease') is not False:
        raise Refusal('the release is not ' + tag)
    check_assets(api, release.get('assets'), wants, None)
    if tag_commit(api, tag) != commit:
        raise Refusal('tag ' + tag + ' is not at ' + commit)
    _, latest = api.call('GET', '/repos/' + REPO + '/releases/latest')
    if not (isinstance(latest, dict) and latest.get('tag_name') == tag and latest.get('id') == release_id):
        raise Refusal('the latest release is ' + str(latest.get('tag_name') if isinstance(latest, dict) else None)
                      + ', not ' + tag)
    return release


# ---------------------------------------------------------------------------------------------
# The summary and the command
# ---------------------------------------------------------------------------------------------

def run_facts(environ, record):
    server = environ.get('GITHUB_SERVER_URL', '')
    server = server if SERVER_RE.fullmatch(server) else 'https://github.com'
    repo = environ.get('GITHUB_REPOSITORY', '')
    repo = repo if re.fullmatch(r'[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+', repo) else REPO
    run = environ.get('GITHUB_RUN_ID', '')
    run = run if RUN_RE.fullmatch(run) else str(record['run_id'])
    attempt = environ.get('GITHUB_RUN_ATTEMPT', '')
    attempt = attempt if RUN_RE.fullmatch(attempt) else str(record['run_attempt'])
    return server + '/' + repo + '/actions/runs/' + run, attempt


def write_summary(path, lines, token):
    text = scrub('\n'.join(lines) + '\n', token)
    try:
        with open(str(path), 'a', encoding='utf-8') as handle:
            handle.write(text)
    except OSError:
        pass


def scrub(text, token):
    text = text.replace(token, '***') if token else text
    return ''.join(ch if ch == '\n' or (ch.isprintable()) else ' ' for ch in text)


def publish(args, environ, transport, fetch, token, state):
    version, commit = args.version, args.commit
    record, assets = read_candidate(args.candidate, version, commit)
    assets.append(read_signature(args.signature))
    assets += source_crates(record, args.source, commit, fetch)
    notes = read_notes(args.source, commit)
    names = [asset.name for asset in assets]
    if len(names) != 8 or len(set(names)) != 8:
        raise Refusal('the release does not have exactly eight assets')
    wants = {asset.name: asset for asset in assets}
    api = Api(transport)
    check_absent(api, version)

    # The first write. From here a failure leaves the draft where it is.
    release = create_draft(api, version, commit, notes)
    state['release_id'] = release['id']
    state['url'] = release.get('html_url')
    check_draft(release, version, notes)
    upload_all(api, release['id'], assets)
    read_back_assets(api, release['id'], wants)
    api.call('PATCH', '/repos/' + REPO + '/releases/' + str(release['id']), {'draft': False, 'make_latest': 'true'})
    state['published'] = True
    try:
        final = read_back_published(api, release['id'], version, commit, wants)
    except Refusal as error:
        raise Refusal('the release was published, but its readback failed: ' + str(error))
    run_url, attempt = run_facts(environ, record)
    url = final.get('html_url')
    url = url if isinstance(url, str) and url.startswith('https://') else 'https://github.com/' + REPO + '/releases/tag/v' + version
    lines = ['## Release', '', 'rdy ' + version + ' is published as the latest release: ' + url,
             'Commit ' + commit + ', from the candidate run ' + run_url + ' (attempt ' + attempt + ').', '',
             '| asset | sha256 | size |', '| --- | --- | --- |']
    lines += ['| ' + a.name + ' | ' + a.sha256 + ' | ' + str(a.size) + ' |' for a in assets]
    write_summary(args.summary, lines, token)


def failure_summary(args, reason, state, token):
    tag = 'v' + args.version
    if state.get('published'):
        lines = ['## Release published, readback refused', '', 'Release ' + tag + ' is published. ' + reason]
    else:
        lines = ['## Release not published', '', reason, '',
                 'The draft ' + tag + (' (' + str(state['url']) + ')' if state.get('url') else '')
                 + ' is left in place. A rerun refuses because the release exists. Check the draft, then publish '
                 'it or delete it by hand.']
    write_summary(args.summary, lines, token)


def version_arg(value):
    if not cand.VERSION_RE.fullmatch(value):
        raise argparse.ArgumentTypeError('expected 0.<minor>.0')
    return value


def commit_arg(value):
    if not cand.COMMIT_RE.fullmatch(value):
        raise argparse.ArgumentTypeError('expected a full 40-hex SHA')
    return value


def parser():
    top = argparse.ArgumentParser(prog='release_publish.py', description='Publish one release from the candidate run.')
    sub = top.add_subparsers(dest='command')
    sub.required = True
    one = sub.add_parser('publish')
    one.add_argument('--version', type=version_arg, required=True)
    one.add_argument('--commit', type=commit_arg, required=True)
    for name in ('candidate', 'signature', 'source', 'summary'):
        one.add_argument('--' + name, type=Path, required=True)
    return top


def main(argv=None, environ=None, transport=None, fetch=None):
    args = parser().parse_args(argv)
    environ = os.environ if environ is None else environ
    token = environ.get('GH_TOKEN', '')
    state = {}
    try:
        if not token:
            raise Refusal('GH_TOKEN is not set')
        publish(args, environ, Urllib(token) if transport is None else transport,
                fetch_crate if fetch is None else fetch, token, state)
    except Refusal as error:
        reason = scrub(' '.join(str(error).split()), token)
        sys.stderr.write('release publish: ' + reason + '\n')
        if state:
            failure_summary(args, reason, state, token)
        return 1
    except (OSError, cand.ControllerError) as error:
        reason = scrub(' '.join(str(error).split()) or 'a file operation failed', token)
        sys.stderr.write('release publish: ' + reason + '\n')
        if state:
            failure_summary(args, reason, state, token)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
