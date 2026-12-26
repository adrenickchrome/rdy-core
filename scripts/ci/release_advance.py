#!/usr/bin/env python3
"""The release advancer (FAC-1007).

It shows, from GitHub facts alone, the next step of the release chain for a version V. `plan` writes nothing: no
tag, branch, dispatch, release or comment, and no file other than the step summary and the step output it is told
to. Every request of `plan` is a GET. `push` makes the one write the chain leaves to this workflow: it creates the
ref `refs/tags/candidate/v<V>` at S, and reads it back.

Facts are read first, from the checkout (`git show`) and the GitHub REST API. `decide(facts)` is one pure
function over those facts. A failed read exits 1 with `release advance: <reason>`; any decision, holds
included, exits 0.

The stages, in order. The first one that is not done gives the next action:
  published > rel > gate > build > security > candidate > publish

The next action is one of:
  none            the release is published
  hand            a hand step: `push rel/<V> at S`, by the founder or the controller App; never the workflow
  wait            a run is not finished, or has not started
  hold            something failed; the reason names the run or the job
  push-candidate  gate, build and security passed and the tag candidate/v<V> is absent: `push` may create it at S

The candidate run publishes the release in its own last job (`Publish release`); `publish` waits on that job.

`plan --github-output FILE` appends `action`, `version` and `sha` to FILE. `push` takes the token from the
environment variable GH_TOKEN, and the version and the S of the plan it was started for from PUSH_VERSION and
PUSH_SHA. It reads the facts again and refuses unless the plan still says push-candidate for that V and S. It
makes exactly one ref create, never a second one, and a 422 or an existing tag refuses.

Standard library only. Run it as `/usr/bin/python3 -I -B scripts/ci/release_advance.py plan`.
"""
import argparse
import ast
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request

REPOSITORY = 'adrenickchrome/rdy-core'
API = 'https://api.github.com'
MIB = 1024 * 1024
BODY_MAX = 4 * MIB
REQUEST_DEADLINE = 60             # seconds for one request
RUNS_MAX = 100                    # one page of runs, newest first

VERSION_RE = re.compile(r'[0-9]{1,9}\.[0-9]{1,9}\.[0-9]{1,9}')
SHA_RE = re.compile(r'[0-9a-f]{40}')
REPOSITORY_RE = re.compile(r'[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+')

CALLER_WORKFLOWS = ('release.yml', 'release-evidence.yml', 'release-approval.yml')
ELIGIBILITY_PATH = 'scripts/release/eligibility.py'
GATE_WORKFLOW = 'gate.yml'
BUILD_WORKFLOW = 'release-build.yml'
CANDIDATE_WORKFLOW = 'release-candidate.yml'
PUBLISH_JOB = 'Publish release'   # the last job of release-candidate.yml, by its `name:`

STAGES = ('published', 'rel', 'gate', 'build', 'security', 'candidate', 'publish')


class Failure(Exception):
    """A read that did not complete. The run exits 1; nothing is decided."""


# ---- readers: text in, facts out (no I/O) -------------------------------------------------------------------

def workspace_version(cargo_text):
    """`[workspace.package] version` of Cargo.toml."""
    section = re.search(r'(?ms)^\[workspace\.package\][ \t]*\n(.*?)(?=^\[|\Z)', cargo_text)
    found = section and re.search(r'(?m)^version[ \t]*=[ \t]*"([^"]*)"', section.group(1))
    if not found:
        raise Failure('Cargo.toml has no [workspace.package] version')
    return found.group(1)


def read_pin(texts):
    """The one trusted signer revision of the three caller workflows.

    `texts` maps each workflow file name to its text. Each file must name the pin as the literal `ref:` of every
    checkout with `path: trusted`, and every such ref in all three files must be one and the same 40-hex SHA."""
    pins = {}
    for name in CALLER_WORKFLOWS:
        text = texts.get(name)
        if text is None:
            raise Failure(name + ' is not readable')
        found = set()
        for block in re.finditer(r'(?m)^([ \t]+)with:[ \t]*\n((?:\1[ \t]+\S.*\n?)+)', text):
            keys = dict(re.findall(r'(?m)^[ \t]+([A-Za-z0-9_-]+):[ \t]*(\S.*?)[ \t]*(?:#.*)?$', block.group(2)))
            if keys.get('path') == 'trusted':
                found.add(keys.get('ref', ''))
        if not found:
            raise Failure(name + ' has no trusted checkout with a literal ref')
        pins[name] = found
    every = set().union(*pins.values())
    if len(every) != 1 or not SHA_RE.fullmatch(next(iter(every))):
        raise Failure('the trusted pin differs across ' + ', '.join(CALLER_WORKFLOWS) + ': '
                      + '; '.join(name + ' ' + ','.join(sorted(pins[name])) for name in CALLER_WORKFLOWS))
    return next(iter(every))


def _strings(tree, wanted):
    """Module-level names of `tree` that hold a string, a tuple of strings or a dict of strings. A name that
    stands for a string resolves where it is used. Nothing is imported or run."""
    scalars = {}
    found = {}

    def value(node):
        if isinstance(node, ast.Constant) and isinstance(node.value, str):
            return node.value
        if isinstance(node, ast.Name) and node.id in scalars:
            return scalars[node.id]
        raise Failure('a module-level value is not a string or a name of one')

    for node in tree.body:
        if isinstance(node, ast.Assign) and len(node.targets) == 1:
            target, expr = node.targets[0], node.value
        elif isinstance(node, ast.AnnAssign) and node.value is not None:
            target, expr = node.target, node.value
        else:
            continue
        if not isinstance(target, ast.Name):
            continue
        if target.id in wanted:
            if isinstance(expr, ast.Dict):
                found[target.id] = {value(k): value(v) for k, v in zip(expr.keys, expr.values)}
            elif isinstance(expr, (ast.Tuple, ast.List)):
                found[target.id] = tuple(value(e) for e in expr.elts)
            else:
                raise Failure(target.id + ' is not a dict or a tuple of strings')
        elif isinstance(expr, ast.Constant) and isinstance(expr.value, str):
            scalars[target.id] = expr.value
    return found


def read_security_policy(eligibility_text):
    """SECURITY_WORKFLOWS (required job name -> workflow path) and SECURITY_EVENTS, read with ast."""
    try:
        tree = ast.parse(eligibility_text)
    except SyntaxError as err:
        raise Failure(ELIGIBILITY_PATH + ' at the trusted pin does not parse: ' + str(err))
    found = _strings(tree, ('SECURITY_WORKFLOWS', 'SECURITY_EVENTS'))
    for name in ('SECURITY_WORKFLOWS', 'SECURITY_EVENTS'):
        if not found.get(name):
            raise Failure(ELIGIBILITY_PATH + ' at the trusted pin has no ' + name)
    return found['SECURITY_WORKFLOWS'], list(found['SECURITY_EVENTS'])


# ---- the decision (pure) -------------------------------------------------------------------------------------

def _newest(rows):
    return max(rows, key=lambda row: (row.get('created_at', ''), row['id'])) if rows else None


def _security_state(facts):
    """(state, detail) of the security stage. Each required workflow is judged by its newest completed run at S
    with an allowed event (by run id, as the producer does), never by an older success. Without a completed run,
    or with a newer run still in progress, it waits; a newest run that did not conclude success, or a required job
    of it that is missing, repeated or not successful, holds."""
    trust = facts['trust']
    waiting, failing = [], []
    for path in sorted(set(trust['required'].values())):
        entry = facts['security'].get(path) or {}
        if entry.get('run_id') is None:
            waiting.append(path + ' (no completed run)')
            continue
        if entry.get('newer_in_progress'):
            waiting.append(path + ' (a newer run is in progress)')
            continue
        where = path + ' run ' + str(entry['run_id'])
        for name in sorted(job for job, wanted in trust['required'].items() if wanted == path):
            named = (entry.get('jobs') or {}).get(name) or []
            if len(named) != 1:
                failing.append('job "' + name + '" of ' + where + ' is ' + ('missing' if not named else 'repeated'))
            elif entry.get('conclusion') != 'success':
                failing.append('job "' + name + '" of ' + where + ': the run concluded ' + str(entry.get('conclusion')))
            elif named[0].get('status') != 'completed' or named[0].get('conclusion') != 'success':
                failing.append('job "' + name + '" of ' + where + ' concluded ' + str(named[0].get('conclusion')))
    if failing:
        return 'hold', 'the newest completed run at S does not pass: ' + '; '.join(failing)
    if waiting:
        return 'wait', 'no finished newest run at S yet for: ' + ', '.join(waiting)
    return 'done', 'every required job passed in the newest completed run at S'


def _row(name, state, detail, **record):
    row = {'stage': name, 'state': state, 'detail': detail}
    if record:
        row['record'] = record
    return row


def _run_stage(name, run, what, passed):
    """A stage that waits on one run: (row, None) when it passed, else (row, action)."""
    label = what + ' run ' + str(run['run_id'])
    if run['status'] != 'completed':
        return _row(name, 'wait', label + ' is ' + str(run['status']), run_id=run['run_id']), {'kind': 'wait'}
    if run['conclusion'] != 'success':
        reason = label + ' concluded ' + str(run['conclusion'])
        return _row(name, 'hold', reason, run_id=run['run_id']), {'kind': 'hold', 'reason': reason}
    return _row(name, 'done', label + ' passed', **passed), None


def _stage_steps(facts):
    """The stages in order, one step each: `(row, action)`, where the action is None when the stage is done. An
    action has a kind: hand, push-candidate, wait or hold."""
    version, sha = facts['version'], facts['sha']

    def rel():
        if facts['rel_head'] is None:
            return (_row('rel', 'todo', 'branch rel/' + version + ' is absent'),
                    {'kind': 'hand', 'text': 'push rel/' + version + ' at ' + sha})
        return _row('rel', 'done', 'rel/' + version + ' is at ' + facts['rel_head']), None

    def pushed(name):
        # the gate run and the build run both start on the push of S to rel/<V>
        run = facts[name]
        if run is None:
            return _row(name, 'wait', 'no ' + name + ' push run at S yet'), {'kind': 'wait'}
        return _run_stage(name, run, name, {'run_id': run['run_id']})

    def gate():
        return pushed('gate')

    def build():
        return pushed('build')

    def security():
        state, detail = _security_state(facts)
        if state == 'done':
            return _row('security', 'done', detail), None
        return _row('security', state, detail), {'kind': state, 'reason': detail}

    def candidate():
        run = facts['candidate']
        if not facts['candidate_tag']:
            return (_row('candidate', 'todo', 'tag candidate/v' + version + ' is absent'),
                    {'kind': 'push-candidate', 'text': 'push candidate/v' + version + ' at ' + sha})
        if run is None:
            return _row('candidate', 'wait', 'no release-candidate push run at S yet'), {'kind': 'wait'}
        label = 'candidate run ' + str(run['run_id'])
        if run['status'] == 'completed' and run['conclusion'] != 'success':
            reason = label + ' concluded ' + str(run['conclusion'])
            return _row('candidate', 'hold', reason, run_id=run['run_id']), {'kind': 'hold', 'reason': reason}
        if run['status'] == 'completed' and run['artifact_id'] is None:
            reason = ('the candidate artifact rdy-candidate-a' + str(run['attempt']) + ' of run ' + str(run['run_id'])
                      + ' is missing or expired; a fresh candidate run is needed')
            return _row('candidate', 'hold', reason, run_id=run['run_id']), {'kind': 'hold', 'reason': reason}
        return (_row('candidate', 'done', 'tag candidate/v' + version + ' started ' + label + ', which is '
                     + str(run['status']), run_id=run['run_id'], attempt=run['attempt'],
                     artifact_id=run['artifact_id']), None)

    def publish():
        # The candidate run publishes the release in its last job; this stage waits on that job. A published
        # release never gets here: `decide` stops at the first stage.
        run = facts['candidate']
        label = PUBLISH_JOB + ' job of candidate run ' + str(run['run_id'])
        job = run.get('publish')
        if job and job['status'] == 'completed' and job['conclusion'] != 'success':
            reason = label + ' concluded ' + str(job['conclusion'])
            return _row('publish', 'hold', reason, run_id=run['run_id']), {'kind': 'hold', 'reason': reason}
        if not job:
            detail = label + ' has not started'
        elif job['status'] == 'completed':
            detail = label + ' concluded success; release v' + version + ' is not published yet'
        else:
            detail = label + ' is ' + str(job['status'])
        return _row('publish', 'wait', detail, run_id=run['run_id']), {'kind': 'wait'}

    return (rel, gate, build, security, candidate, publish)


def decide(facts):
    """The plan for `facts`. Pure: no read, no write, no clock. Its one write action is push-candidate."""
    holds = []
    release = facts['release']
    if release and not release['draft']:
        stages = [_row('published', 'done', 'release v' + facts['version'] + ' is published')]
        stages += [_row(name, 'skipped', 'already published') for name in STAGES[1:]]
        return _plan(facts, stages, {'kind': 'none', 'text': 'none'}, holds)

    stages = [_row('published', 'open', 'release v' + facts['version'] + ' is not published')]
    action = None
    for step in _stage_steps(facts):
        if action is not None:
            break
        row, action = step()
        stages.append(row)
        if action and action['kind'] == 'hold':
            holds.append({'kind': row['stage'], 'reason': action['reason']})
    stages += [_row(name, 'pending', 'after the first stage that is not done') for name in STAGES[len(stages):]]

    if action['kind'] == 'hold':
        result = {'kind': 'hold', 'text': 'hold: ' + action['reason']}
    elif action['kind'] == 'wait':
        result = {'kind': 'wait', 'text': 'wait'}
    else:
        result = {'kind': action['kind'], 'text': action['text']}
    return _plan(facts, stages, result, holds)


def _plan(facts, stages, action, holds):
    return {'version': facts['version'], 'sha': facts['sha'], 'stages': stages, 'next_action': action,
            'holds': holds}


def render_summary(plan):
    """The step summary: a short Markdown table of the stages, the next action and the holds."""
    lines = ['## Release advance plan for v' + plan['version'] + ' at `' + plan['sha'][:12] + '`', '',
             '| Stage | State | Detail |', '| --- | --- | --- |']
    for row in plan['stages']:
        lines.append('| ' + row['stage'] + ' | ' + row['state'] + ' | ' + row['detail'].replace('|', '/') + ' |')
    lines += ['', 'Next action: `' + plan['next_action']['text'] + '`']
    lines += ['', 'Holds:'] + (['- ' + hold['reason'] for hold in plan['holds']] or ['- none'])
    return '\n'.join(lines) + '\n'


# ---- GitHub (GET for reading, one POST for the candidate ref) and the checkout --------------------------------

class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


class Transport:
    """The real transport: GET for every read, and the one POST of `push`."""

    def __init__(self, token):
        self.token = token

    def _send(self, request, url, limit):
        opener = urllib.request.build_opener(_NoRedirect)
        try:
            with opener.open(request, timeout=REQUEST_DEADLINE) as response:
                status, head, body = response.status, dict(response.headers), response.read(limit + 1)
        except urllib.error.HTTPError as err:
            status, head, body = err.code, dict(err.headers), err.read(limit + 1)
        except (urllib.error.URLError, OSError) as err:
            raise Failure(request.get_method() + ' ' + url.split('?')[0] + ' failed: ' + str(err))
        if len(body) > limit:
            raise Failure(request.get_method() + ' ' + url.split('?')[0] + ' returned more than ' + str(limit)
                          + ' bytes')
        return status, head, body

    def _headers(self):
        return {'Accept': 'application/vnd.github+json', 'X-GitHub-Api-Version': '2022-11-28',
                'User-Agent': 'rdy-release-advance', 'Authorization': 'Bearer ' + self.token}

    def get(self, url, limit):
        """(status, headers, body) of one GET; the body is cut off at `limit` bytes and refused above it."""
        return self._send(urllib.request.Request(url, headers=self._headers()), url, limit)

    def post(self, url, payload, limit):
        """(status, headers, body) of the one POST of `push`; a redirect is not followed."""
        headers = dict(self._headers(), **{'Content-Type': 'application/json'})
        data = json.dumps(payload).encode()
        return self._send(urllib.request.Request(url, data=data, headers=headers, method='POST'), url, limit)


class Api:
    """The read-only GitHub facts of one repository."""
    def __init__(self, transport, repository):
        if not REPOSITORY_RE.fullmatch(repository):
            raise Failure('the repository name is malformed')
        self.transport = transport
        self.root = API + '/repos/' + repository

    def _json(self, path, absent=False):
        url = self.root + path
        status, _, body = self.transport.get(url, BODY_MAX)
        if status == 404 and absent:
            return None
        if status != 200:
            raise Failure('GET ' + path.split('?')[0] + ' answered ' + str(status))
        try:
            value = json.loads(body)
        except ValueError:
            raise Failure('GET ' + path.split('?')[0] + ' did not answer JSON')
        if not isinstance(value, (dict, list)):
            raise Failure('GET ' + path.split('?')[0] + ' answered an unexpected shape')
        return value

    def release(self, tag):
        value = self._json('/releases/tags/' + urllib.parse.quote(tag, safe=''), absent=True)
        if value is None:
            return None
        if not isinstance(value, dict) or value.get('tag_name') != tag or not isinstance(value.get('draft'), bool):
            raise Failure('the release read for ' + tag + ' is malformed')
        return {'draft': value['draft']}

    def ref_sha(self, ref):
        """The object SHA of an exact ref such as `heads/rel/0.70.0`, or None when it is absent."""
        value = self._json('/git/ref/' + urllib.parse.quote(ref, safe='/'), absent=True)
        if value is None:
            return None
        sha = value.get('object', {}).get('sha') if isinstance(value, dict) else None
        if not isinstance(sha, str) or not SHA_RE.fullmatch(sha):
            raise Failure('the ref read for ' + ref + ' is malformed')
        return sha

    def runs(self, workflow, **query):
        """The newest runs of one workflow file (one page), as plain rows."""
        query['per_page'] = str(RUNS_MAX)
        value = self._json('/actions/workflows/' + workflow + '/runs?' + urllib.parse.urlencode(query))
        rows = value.get('workflow_runs') if isinstance(value, dict) else None
        if not isinstance(rows, list):
            raise Failure('the runs read for ' + workflow + ' is malformed')
        found = []
        for row in rows:
            try:
                found.append({'id': int(row['id']), 'attempt': int(row['run_attempt']), 'status': row['status'],
                              'conclusion': row['conclusion'], 'event': row['event'], 'head_sha': row['head_sha'],
                              'head_branch': row.get('head_branch'), 'created_at': row.get('created_at') or ''})
            except (KeyError, TypeError, ValueError, AttributeError):
                raise Failure('a run of ' + workflow + ' is malformed')
        return found

    def jobs(self, run_id):
        value = self._json('/actions/runs/' + str(run_id) + '/jobs?filter=latest&per_page=100')
        rows = value.get('jobs') if isinstance(value, dict) else None
        if not isinstance(rows, list):
            raise Failure('the jobs read for run ' + str(run_id) + ' is malformed')
        return [{'name': row.get('name'), 'status': row.get('status'), 'conclusion': row.get('conclusion')}
                for row in rows if isinstance(row, dict)]

    def artifact_id(self, run_id, name, absent_ok=False):
        """The id of the one unexpired artifact `name` of a run. With `absent_ok`, an artifact that is missing or
        expired is None; any other bad read still fails."""
        value = self._json('/actions/runs/' + str(run_id) + '/artifacts?per_page=100')
        rows = value.get('artifacts') if isinstance(value, dict) else None
        if not isinstance(rows, list):
            raise Failure('the artifacts read for run ' + str(run_id) + ' is malformed')
        found = [row for row in rows if isinstance(row, dict) and row.get('name') == name]
        if absent_ok and all(row.get('expired') for row in found):
            return None
        if len(found) != 1 or found[0].get('expired') or not isinstance(found[0].get('id'), int):
            raise Failure('run ' + str(run_id) + ' has no single unexpired artifact ' + name)
        return found[0]['id']


class RefWriter:
    """The one write: a ref create."""

    def __init__(self, transport, repository):
        if not REPOSITORY_RE.fullmatch(repository):
            raise Failure('the repository name is malformed')
        self.transport = transport
        self.root = API + '/repos/' + repository

    def create(self, ref, sha):
        """POST /git/refs once. Only a 201 is a success: a 422 (the ref exists) or any other answer is a refusal."""
        status, _, _ = self.transport.post(self.root + '/git/refs', {'ref': ref, 'sha': sha}, BODY_MAX)
        if status != 201:
            raise Failure('POST /git/refs for ' + ref + ' answered ' + str(status) + '; nothing else was written')


def git_show(rev, path, cwd='.'):
    """A file of the checkout at a revision; a failed read is a failure."""
    done = subprocess.run(['git', 'show', rev + ':' + path], cwd=cwd, capture_output=True)
    if done.returncode != 0:
        raise Failure('git show ' + rev + ':' + path + ' failed')
    try:
        return done.stdout.decode('utf-8')
    except UnicodeDecodeError:
        raise Failure(path + ' at ' + rev + ' is not UTF-8')


def git_head(cwd='.'):
    done = subprocess.run(['git', 'rev-parse', 'HEAD'], cwd=cwd, capture_output=True, text=True)
    sha = done.stdout.strip()
    if done.returncode != 0 or not SHA_RE.fullmatch(sha):
        raise Failure('git rev-parse HEAD failed')
    return sha


def read_facts(api, show, main_head, version_input):
    """Every fact `decide` needs. `show(rev, path)` reads a file of the checkout; `api` is read-only."""
    version = version_input or workspace_version(show(main_head, 'Cargo.toml'))
    if not VERSION_RE.fullmatch(version):
        raise Failure('the version "' + version[:40] + '" is not <major>.<minor>.<patch>')
    rel_head = api.ref_sha('heads/rel/' + version)
    sha = rel_head or main_head

    pin = read_pin({name: show(main_head, '.github/workflows/' + name) for name in CALLER_WORKFLOWS})
    required, events = read_security_policy(show(pin, ELIGIBILITY_PATH))

    def pushed_run(workflow):
        """The newest run of `workflow` that a push of S to rel/<V> started, or None."""
        if not rel_head:
            return None
        run = _newest([run for run in api.runs(workflow, event='push', branch='rel/' + version, head_sha=sha)
                       if run['event'] == 'push' and run['head_sha'] == sha
                       and run['head_branch'] == 'rel/' + version])
        return run and {'run_id': run['id'], 'attempt': run['attempt'], 'status': run['status'],
                        'conclusion': run['conclusion']}

    gate = pushed_run(GATE_WORKFLOW)
    build = pushed_run(BUILD_WORKFLOW)

    security = {}
    for path in sorted(set(required.values())):
        # The newest completed allowed-event run at S, by run id; a newer allowed-event run not yet completed.
        runs = [run for run in api.runs(os.path.basename(path), head_sha=sha, exclude_pull_requests='true')
                if run['head_sha'] == sha and run['event'] in events]
        done = [run for run in runs if run['status'] == 'completed']
        newest = max(done, key=lambda r: r['id']) if done else None
        entry = {'run_id': None, 'conclusion': None, 'newer_in_progress': False, 'jobs': {}}
        if newest:
            listed = api.jobs(newest['id'])
            entry = {'run_id': newest['id'], 'conclusion': newest['conclusion'],
                     'newer_in_progress': any(r['status'] != 'completed' and r['id'] > newest['id'] for r in runs),
                     'jobs': {name: [{'status': job['status'], 'conclusion': job['conclusion']}
                                     for job in listed if job['name'] == name]
                              for name in sorted(required) if required[name] == path}}
        security[path] = entry

    candidate_tag = api.ref_sha('tags/candidate/v' + version) is not None
    candidate = None
    if candidate_tag:
        run = _newest([r for r in api.runs(CANDIDATE_WORKFLOW, event='push', head_sha=sha)
                       if r['event'] == 'push' and r['head_sha'] == sha])
        if run:
            candidate = {'run_id': run['id'], 'attempt': run['attempt'], 'status': run['status'],
                         'conclusion': run['conclusion'], 'artifact_id': None, 'publish': None}
            if run['status'] == 'completed' and run['conclusion'] == 'success':
                candidate['artifact_id'] = api.artifact_id(run['id'], 'rdy-candidate-a' + str(run['attempt']),
                                                           absent_ok=True)
            named = [job for job in api.jobs(run['id']) if job['name'] == PUBLISH_JOB]
            if len(named) == 1:
                candidate['publish'] = {'status': named[0]['status'], 'conclusion': named[0]['conclusion']}

    release = api.release('v' + version)
    return {'version': version, 'main_head': main_head, 'sha': sha, 'release': release, 'rel_head': rel_head,
            'gate': gate, 'build': build, 'trust': {'pin': pin, 'required': required, 'events': events},
            'security': security, 'candidate_tag': candidate_tag, 'candidate': candidate}


def push(api, writer, show, main_head, version, sha):
    """Make the candidate tag, once, when the facts read again still say to. Returns the one line to print."""
    plan = decide(read_facts(api, show, main_head, version))
    action = plan['next_action']
    if action['kind'] != 'push-candidate' or plan['version'] != version or plan['sha'] != sha:
        raise Failure('refused: the plan for v' + version + ' at ' + sha + ' is now "' + action['text'] + '" for v'
                      + plan['version'] + ' at ' + plan['sha'] + ', not push-candidate')
    ref = 'refs/tags/candidate/v' + version
    writer.create(ref, sha)
    found = api.ref_sha('tags/candidate/v' + version)
    if found != sha:
        raise Failure('the ref ' + ref + ' was created but read back as ' + str(found) + ', not ' + sha)
    return 'pushed ' + ref + ' at ' + sha


def _append(path, text):
    with open(path, 'a', encoding='utf-8') as out:
        out.write(text)


def main(argv=None, env=None):
    parser = argparse.ArgumentParser(prog='release_advance.py', description=__doc__.split('\n')[0])
    parser.add_argument('command', choices=['plan', 'push'])
    parser.add_argument('--summary', help='plan: a file to append the Markdown summary to')
    parser.add_argument('--github-output', help='plan: a file to append action, version and sha to')
    args = parser.parse_args(argv)
    env = os.environ if env is None else env
    repository = env.get('GITHUB_REPOSITORY') or REPOSITORY
    try:
        if args.command == 'push':
            token = env.get('GH_TOKEN', '')
            if not token:
                raise Failure('GH_TOKEN is not set')
            version, sha = (env.get('PUSH_VERSION') or '').strip(), (env.get('PUSH_SHA') or '').strip()
            if not VERSION_RE.fullmatch(version) or not SHA_RE.fullmatch(sha):
                raise Failure('PUSH_VERSION and PUSH_SHA must be <major>.<minor>.<patch> and a 40-hex SHA')
            transport = Transport(token)
            line = push(Api(transport, repository), RefWriter(transport, repository), git_show, git_head(),
                        version, sha)
        else:
            token = env.get('GITHUB_TOKEN', '')
            if not token:
                raise Failure('GITHUB_TOKEN is not set')
            api = Api(Transport(token), repository)
            plan = decide(read_facts(api, git_show, git_head(), (env.get('INPUT_VERSION') or '').strip()))
            if args.summary:
                _append(args.summary, render_summary(plan))
            if args.github_output:
                _append(args.github_output, 'action=' + plan['next_action']['kind'] + '\nversion=' + plan['version']
                        + '\nsha=' + plan['sha'] + '\n')
            line = json.dumps(plan, indent=2, sort_keys=True)
    except (Failure, OSError, ValueError, subprocess.SubprocessError) as err:
        print('release advance: ' + str(err), file=sys.stderr)
        return 1
    print(line)
    return 0


if __name__ == '__main__':
    sys.exit(main())
