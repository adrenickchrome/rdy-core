#!/usr/bin/env python3
"""The read-only release advancer (FAC-1007 Phase 0).

It shows, from GitHub facts alone, the next step of the release chain for a version V, and names what blocks
each write. It writes nothing: no tag, branch, dispatch, release, comment or file other than the step summary.
The token is the job's read-only token and every request is a GET.

Facts are read first, from the checkout (`git show`) and the GitHub REST API. `decide(facts)` is one pure
function over those facts. A failed read exits 1 with `release advance: <reason>`; any decision, holds
included, exits 0. A hold never becomes an advance: this phase prints a dry-run plan only.

The stages, in order. The first one that is not done gives the next action:
  published > rel > gate > security > candidate > evidence > release

Holds that stand beside the stages (each is listed whatever the stage):
  trusted parser   the job names that scripts/release/eligibility.py requires at the trusted pin
                   (SECURITY_WORKFLOWS) must exist, by exact `name:`, in their workflow files at S
  App binding      a coordinator of release-keys/evidence-policy.json with a non-null app_id and
                   installation_id, whose app_id equals the repository variable
                   RDY_RELEASE_CONTROLLER_APP_ID; otherwise every write action is held
  attestation      the attestation input groups that no producer has made at S. CI produces only the advisory
                   group (release-attestation-inputs.yml, a successful run at S on candidate/v<V> with its
                   artifact); tutorials, audit and export_receipt_body are external groups and always held,
                   each with its contract. This script never builds, encodes or downloads attestation bytes

Standard library only. Run it as `/usr/bin/python3 -I -B scripts/ci/release_advance.py plan`.
"""
import argparse
import ast
import hashlib
import io
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request
import zipfile

REPOSITORY = 'adrenickchrome/rdy-core'
API = 'https://api.github.com'
MIB = 1024 * 1024
BODY_MAX = 4 * MIB
RECORD_MAX = 1 * MIB              # the evidence artifact download, at most
REQUEST_DEADLINE = 60             # seconds for one request
RUNS_MAX = 100                    # one page of runs, newest first

VERSION_RE = re.compile(r'[0-9]{1,9}\.[0-9]{1,9}\.[0-9]{1,9}')
SHA_RE = re.compile(r'[0-9a-f]{40}')
REPOSITORY_RE = re.compile(r'[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+')

CALLER_WORKFLOWS = ('release.yml', 'release-evidence.yml', 'release-approval.yml')
ELIGIBILITY_PATH = 'scripts/release/eligibility.py'
POLICY_PATH = 'release-keys/evidence-policy.json'
GATE_WORKFLOW = 'gate.yml'
CANDIDATE_WORKFLOW = 'release-candidate.yml'
EVIDENCE_WORKFLOW = 'release-evidence.yml'
EVIDENCE_MEMBER = 'release-record.json'
ATTESTATION_WORKFLOW = 'release-attestation-inputs.yml'

STAGES = ('published', 'rel', 'gate', 'security', 'candidate', 'evidence', 'release')
# Attestation input groups: the coordinator builds them with scripts/release_producers/evidence.py. CI produces
# the advisory group only; the other three are external and each states its contract (the plan's Disposition).
PRODUCER_INPUTS = (
    ('tutorials', ('tutorials',)),
    ('advisory', ('advisory_fetch', 'advisory_log')),
    ('audit', ('audit_reference', 'audit_body')),
    ('export_receipt_body', ('export_receipt_body',)),
)
EXTERNAL_GROUPS = {
    'tutorials': 'external: it needs a fresh LLM agent session per target, so an agent and a model credential; '
                 'Phase 1A adds no secret and no agent',
    'audit': 'external: the body holds the tutorial transcripts and a provenance review',
    'export_receipt_body': 'external: the writer makes it from rdy-design, which Actions cannot read',
}
APP_HOLD = 'no enrolled release-controller App'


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


def _unquote(text):
    text = re.sub(r'[ \t]+#.*$', '', text.strip())
    if len(text) > 1 and text[0] == text[-1] and text[0] in '"\'':
        return text[1:-1]
    return text


def _expand(name, block):
    """The names a job's `name:` stands for. A `${{ matrix.<key> }}` expands over the job's inline matrix list
    `<key>: [a, b]`; any other expression stays literal, so it matches no required name."""
    keys = re.findall(r'\$\{\{\s*matrix\.([A-Za-z0-9_-]+)\s*\}\}', name)
    names = [name]
    for key in dict.fromkeys(keys):
        found = re.search(r'(?m)^\s+' + re.escape(key) + r':[ \t]*\[(.*?)\][ \t]*(?:#.*)?$', block)
        if not found:
            return [name]
        values = [_unquote(value) for value in found.group(1).split(',') if value.strip()]
        names = [re.sub(r'\$\{\{\s*matrix\.' + re.escape(key) + r'\s*\}\}', value, each)
                 for each in names for value in values]
    return names


def job_names(workflow_text):
    """The literal `name:` of each job of a workflow whose jobs sit at two-space indent, with an inline matrix
    expanded."""
    lines = workflow_text.split('\n')
    try:
        start = lines.index('jobs:') + 1
    except ValueError:
        raise Failure('a workflow has no jobs')
    blocks = []
    for line in lines[start:]:
        if line.strip() == '' or line.lstrip().startswith('#'):
            continue
        if not line.startswith(' '):
            break   # the next top-level key
        if re.fullmatch(r'  [A-Za-z0-9_-]+:[ \t]*', line):
            blocks.append([])
        elif blocks:
            blocks[-1].append(line)
    names = []
    for block in blocks:
        for line in block:
            found = re.fullmatch(r'    name:[ \t]*(.*)', line)
            if found:
                names += _expand(_unquote(found.group(1)), '\n'.join(block))
    return names


def coordinators_of(policy_text):
    try:
        policy = json.loads(policy_text)
        rows = policy['coordinators']
    except (ValueError, KeyError, TypeError):
        raise Failure(POLICY_PATH + ' is not a policy with coordinators')
    if not isinstance(rows, list) or not all(isinstance(row, dict) for row in rows):
        raise Failure(POLICY_PATH + ' coordinators are malformed')
    return rows


def app_bound(coordinators, app_id_var):
    """True only when a coordinator has a non-null app_id and installation_id and its app_id is the repository
    variable RDY_RELEASE_CONTROLLER_APP_ID."""
    var = (app_id_var or '').strip()
    if not var:
        return False
    for row in coordinators:
        app, installation = row.get('app_id'), row.get('installation_id')
        if app is None or installation is None or isinstance(app, bool) or isinstance(installation, bool):
            continue
        if str(app) == var:
            return True
    return False


# ---- the decision (pure) -------------------------------------------------------------------------------------

def _newest(rows):
    return max(rows, key=lambda row: (row.get('created_at', ''), row['id'])) if rows else None


def _security_state(facts):
    """(state, detail) of the security stage. Each required workflow is judged by its newest completed run at S
    with an allowed event (by run id, as the producer does), never by an older success. Without a completed run,
    or with a newer run still in progress, it waits; a newest run that did not conclude success, or a required job
    of it that is missing, repeated or not successful, holds."""
    trust = facts['trust']
    holds = _qualification_holds(facts)
    if holds:
        return 'hold', holds[0]['reason']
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


def _qualification_holds(facts):
    trust, found = facts['trust'], []
    for name in sorted(trust['required']):
        path = trust['required'][name]
        if name not in trust['jobs'].get(path, []):
            found.append({'kind': 'trusted-parser', 'pin': trust['pin'], 'job': name, 'workflow': path,
                          'reason': 'the trusted parser at ' + trust['pin'] + ' requires job "' + name + '" from '
                                    + path + ', and ' + path + ' at S defines no job with that name'})
    return found


def _attestation_hold(facts):
    """The groups still missing: an external group always, the advisory group until CI produced it at S."""
    missing = [(group, inputs) for group, inputs in PRODUCER_INPUTS
               if group in EXTERNAL_GROUPS or not facts['producers'].get(group)]
    if not missing:
        return None
    external = {group: EXTERNAL_GROUPS[group] for group, _ in missing if group in EXTERNAL_GROUPS}
    reason = 'no attestation producer for ' + ', '.join(
        group + ' (' + ', '.join(inputs) + ')' if len(inputs) > 1 else group for group, inputs in missing)
    if external:
        reason += '; ' + '; '.join(group + ' is ' + contract for group, contract in external.items())
    return {'kind': 'attestation', 'missing': [group for group, _ in missing], 'external': external,
            'reason': reason}


def _row(name, state, detail, **record):
    row = {'stage': name, 'state': state, 'detail': detail}
    if record:
        row['record'] = record
    return row


def _release_inputs(version, candidate, evidence):
    return {'mode': 'live', 'version': version,
            'candidate_run_id': str(candidate['run_id']), 'candidate_run_attempt': str(candidate['attempt']),
            'candidate_artifact_id': str(candidate['artifact_id']),
            'evidence_run_id': str(evidence['run_id']), 'evidence_run_attempt': str(evidence['attempt']),
            'evidence_artifact_id': str(evidence['artifact_id']), 'evidence_sha256': evidence['record_sha256'],
            'approvals': '[]'}


def _evidence_inputs(version, candidate):
    # The attestation is never built here: its two inputs are named and left empty.
    return {'version': version,
            'candidate_run_id': str(candidate['run_id']), 'candidate_run_attempt': str(candidate['attempt']),
            'candidate_artifact_id': str(candidate['artifact_id']),
            'attestation_gzip_b64': None, 'attestation_sha256': None, 'approval_runs': '[]'}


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
    """The stages in order, one `(row, action)` each: action is None when the stage is done. Write actions have
    kind `write`; `decide` turns a write into a hold while anything blocks it."""
    version, sha = facts['version'], facts['sha']
    ref = 'refs/tags/candidate/v' + version

    def rel():
        if facts['rel_head'] is None:
            return (_row('rel', 'todo', 'branch rel/' + version + ' is absent'),
                    {'kind': 'write', 'text': 'push rel/' + version + ' at ' + sha})
        return _row('rel', 'done', 'rel/' + version + ' is at ' + facts['rel_head']), None

    def gate():
        run = facts['gate']
        if run is None:
            return _row('gate', 'wait', 'no gate push run at S yet'), {'kind': 'wait'}
        return _run_stage('gate', run, 'gate', {'run_id': run['run_id']})

    def security():
        state, detail = _security_state(facts)
        if state == 'done':
            return _row('security', 'done', detail), None
        return _row('security', state, detail), {'kind': state, 'reason': detail}

    def candidate():
        run = facts['candidate']
        if not facts['candidate_tag']:
            return (_row('candidate', 'todo', 'tag candidate/v' + version + ' is absent'),
                    {'kind': 'write', 'text': 'push candidate/v' + version + ' at ' + sha})
        if run is None:
            return _row('candidate', 'wait', 'no release-candidate push run at S yet'), {'kind': 'wait'}
        if run['status'] == 'completed' and run['conclusion'] == 'success' and run['artifact_id'] is None:
            reason = ('the candidate artifact rdy-candidate-a' + str(run['attempt']) + ' of run ' + str(run['run_id'])
                      + ' is missing or expired; a fresh candidate run is needed')
            return _row('candidate', 'hold', reason, run_id=run['run_id']), {'kind': 'hold', 'reason': reason}
        return _run_stage('candidate', run, 'candidate',
                          {'run_id': run['run_id'], 'attempt': run['attempt'], 'artifact_id': run['artifact_id']})

    def evidence():
        run = facts['evidence']
        if run is None:
            return (_row('evidence', 'todo', 'no successful release-evidence dispatch run at S'),
                    {'kind': 'write', 'text': 'dispatch release-evidence', 'attestation': True,
                     'dispatch': {'workflow': EVIDENCE_WORKFLOW, 'ref': ref,
                                  'inputs': _evidence_inputs(version, facts['candidate'])}})
        return _row('evidence', 'done', 'evidence run ' + str(run['run_id']) + ' succeeded', run_id=run['run_id'],
                    attempt=run['attempt'], artifact_id=run['artifact_id'], record_sha256=run['record_sha256']), None

    def release():
        return (_row('release', 'todo', 'release v' + version + ' is not published'),
                {'kind': 'write', 'text': 'dispatch release.yml mode=live',
                 'dispatch': {'workflow': 'release.yml', 'ref': ref,
                              'inputs': _release_inputs(version, facts['candidate'], facts['evidence'])}})

    return (rel, gate, security, candidate, evidence, release)


def decide(facts):
    """The plan for `facts`. Pure: no read, no write, no clock. It never yields an advance: the output is a
    dry-run plan, and a write action whose blockers are not clear is a hold."""
    holds = _qualification_holds(facts)
    bound = app_bound(facts['coordinators'], facts['app_id_var'])
    if not bound:
        holds.append({'kind': 'app', 'reason': APP_HOLD})
    attestation = _attestation_hold(facts)
    if attestation:
        holds.append(attestation)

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
        # A security hold from the trusted parser is already listed, with its pin, job and workflow.
        if action and action['kind'] == 'hold' and not (row['stage'] == 'security' and _qualification_holds(facts)):
            holds.append({'kind': row['stage'], 'reason': action['reason']})
    stages += [_row(name, 'pending', 'after the first stage that is not done') for name in STAGES[len(stages):]]

    if action['kind'] == 'hold':
        result = {'kind': 'hold', 'text': 'hold: ' + action['reason']}
    elif action['kind'] == 'wait':
        result = {'kind': 'wait', 'text': 'wait'}
    else:
        reasons = ([APP_HOLD] if not bound else []) + ([attestation['reason']]
                                                      if attestation and action.get('attestation') else [])
        if reasons:
            result = {'kind': 'hold', 'text': 'hold: ' + '; '.join(reasons), 'held_action': action['text']}
        else:
            result = {'kind': 'dispatch' if action.get('dispatch') else 'push', 'text': action['text']}
    return _plan(facts, stages, result, holds, action.get('dispatch'))


def _plan(facts, stages, action, holds, dispatch=None):
    return {'mode': 'dry-run', 'version': facts['version'], 'sha': facts['sha'], 'stages': stages,
            'next_action': action, 'would_dispatch': dispatch, 'holds': holds}


def render_summary(plan):
    """The step summary: a short Markdown table of the stages, the next action and the holds."""
    lines = ['## Release advance (dry run) for v' + plan['version'] + ' at `' + plan['sha'][:12] + '`', '',
             '| Stage | State | Detail |', '| --- | --- | --- |']
    for row in plan['stages']:
        lines.append('| ' + row['stage'] + ' | ' + row['state'] + ' | ' + row['detail'].replace('|', '/') + ' |')
    action = plan['next_action']
    lines += ['', 'Next action: `' + action['text'] + '`']
    if action.get('held_action'):
        lines.append('Held action: `' + action['held_action'] + '`')
    if plan['would_dispatch']:
        lines.append('Would dispatch `' + plan['would_dispatch']['workflow'] + '` on `'
                     + plan['would_dispatch']['ref'] + '`; nothing was dispatched.')
    lines += ['', 'Holds:'] + (['- ' + hold['reason'] for hold in plan['holds']] or ['- none'])
    return '\n'.join(lines) + '\n'


# ---- reads: GitHub (GET only) and the checkout --------------------------------------------------------------

class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


class Transport:
    """The real transport. Only GET is implemented: this module has no write path."""

    def __init__(self, token):
        self.token = token

    def get(self, url, limit, authenticated=True, redirect=False):
        """(status, headers, body) of one GET; the body is cut off at `limit` bytes and refused above it."""
        headers = {'Accept': 'application/vnd.github+json', 'X-GitHub-Api-Version': '2022-11-28',
                   'User-Agent': 'rdy-release-advance'}
        if authenticated:
            headers['Authorization'] = 'Bearer ' + self.token
        opener = urllib.request.build_opener(urllib.request.HTTPSHandler()) if redirect else \
            urllib.request.build_opener(_NoRedirect)
        try:
            with opener.open(urllib.request.Request(url, headers=headers), timeout=REQUEST_DEADLINE) as response:
                status, head, body = response.status, dict(response.headers), response.read(limit + 1)
        except urllib.error.HTTPError as err:
            status, head, body = err.code, dict(err.headers), err.read(limit + 1)
        except (urllib.error.URLError, OSError) as err:
            raise Failure('GET ' + url.split('?')[0] + ' failed: ' + str(err))
        if len(body) > limit:
            raise Failure('GET ' + url.split('?')[0] + ' returned more than ' + str(limit) + ' bytes')
        return status, head, body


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

    def record_sha256(self, artifact_id):
        """SHA-256 of the release-record.json member of an artifact; the download is at most 1 MiB."""
        path = '/actions/artifacts/' + str(artifact_id) + '/zip'
        status, head, _ = self.transport.get(self.root + path, RECORD_MAX)
        location = {key.lower(): value for key, value in head.items()}.get('location')
        if status not in (301, 302, 303, 307, 308) or not location or not location.startswith('https://'):
            raise Failure('GET ' + path + ' answered ' + str(status) + ' with no download location')
        status, _, body = self.transport.get(location, RECORD_MAX, authenticated=False, redirect=True)
        if status != 200:
            raise Failure('the artifact ' + str(artifact_id) + ' download answered ' + str(status))
        try:
            with zipfile.ZipFile(io.BytesIO(body)) as archive:
                info = archive.getinfo(EVIDENCE_MEMBER)
                if info.file_size > RECORD_MAX:
                    raise Failure('the ' + EVIDENCE_MEMBER + ' member is over 1 MiB')
                with archive.open(info) as member:
                    data = member.read(RECORD_MAX + 1)
        except (zipfile.BadZipFile, KeyError):
            raise Failure('artifact ' + str(artifact_id) + ' has no readable ' + EVIDENCE_MEMBER + ' member')
        if len(data) > RECORD_MAX:
            raise Failure('the ' + EVIDENCE_MEMBER + ' member is over 1 MiB')
        return hashlib.sha256(data).hexdigest()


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


def read_facts(api, show, main_head, version_input, app_id_var):
    """Every fact `decide` needs. `show(rev, path)` reads a file of the checkout; `api` is read-only."""
    version = version_input or workspace_version(show(main_head, 'Cargo.toml'))
    if not VERSION_RE.fullmatch(version):
        raise Failure('the version "' + version[:40] + '" is not <major>.<minor>.<patch>')
    rel_head = api.ref_sha('heads/rel/' + version)
    sha = rel_head or main_head

    pin = read_pin({name: show(main_head, '.github/workflows/' + name) for name in CALLER_WORKFLOWS})
    required, events = read_security_policy(show(pin, ELIGIBILITY_PATH))
    jobs = {path: job_names(show(sha, path)) for path in sorted(set(required.values()))}

    gate = None
    if rel_head:
        gate = _newest([run for run in api.runs(GATE_WORKFLOW, event='push', branch='rel/' + version, head_sha=sha)
                        if run['event'] == 'push' and run['head_sha'] == sha
                        and run['head_branch'] == 'rel/' + version])
        gate = gate and {'run_id': gate['id'], 'attempt': gate['attempt'], 'status': gate['status'],
                         'conclusion': gate['conclusion']}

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
                         'conclusion': run['conclusion'], 'artifact_id': None}
            if run['status'] == 'completed' and run['conclusion'] == 'success':
                candidate['artifact_id'] = api.artifact_id(run['id'], 'rdy-candidate-a' + str(run['attempt']),
                                                           absent_ok=True)

    # The advisory group counts as produced only by the newest push run at S on candidate/v<V> of the producer
    # workflow, when it succeeded and its artifact is unexpired. Anything else leaves it missing; it never fails.
    producers = {}
    if candidate_tag:
        runs = [r for r in api.runs(ATTESTATION_WORKFLOW, event='push', head_sha=sha)
                if r['event'] == 'push' and r['head_sha'] == sha and r['head_branch'] == 'candidate/v' + version]
        run = max(runs, key=lambda r: r['id']) if runs else None
        if run and run['status'] == 'completed' and run['conclusion'] == 'success':
            artifact_id = api.artifact_id(run['id'], 'rdy-attestation-advisory-a' + str(run['attempt']),
                                          absent_ok=True)
            if artifact_id is not None:
                producers['advisory'] = {'run_id': run['id'], 'attempt': run['attempt'], 'artifact_id': artifact_id}

    evidence = None
    run = _newest([r for r in api.runs(EVIDENCE_WORKFLOW, event='workflow_dispatch', status='success', head_sha=sha)
                   if r['event'] == 'workflow_dispatch' and r['status'] == 'completed'
                   and r['conclusion'] == 'success' and r['head_sha'] == sha])
    if run:
        artifact_id = api.artifact_id(run['id'], 'release-evidence-' + str(run['id']) + '-a' + str(run['attempt']))
        evidence = {'run_id': run['id'], 'attempt': run['attempt'], 'artifact_id': artifact_id,
                    'record_sha256': api.record_sha256(artifact_id)}

    release = api.release('v' + version)
    return {'version': version, 'main_head': main_head, 'sha': sha, 'release': release, 'rel_head': rel_head,
            'gate': gate,
            'trust': {'pin': pin, 'required': required, 'events': events, 'jobs': jobs},
            'security': security, 'candidate_tag': candidate_tag, 'candidate': candidate, 'evidence': evidence,
            'coordinators': coordinators_of(show(sha, POLICY_PATH)), 'app_id_var': app_id_var,
            'producers': producers}


def main(argv=None, env=None):
    parser = argparse.ArgumentParser(prog='release_advance.py', description=__doc__.split('\n')[0])
    parser.add_argument('command', choices=['plan'])
    parser.add_argument('--summary', help='a file to append the Markdown summary to')
    args = parser.parse_args(argv)
    env = os.environ if env is None else env
    try:
        token = env.get('GITHUB_TOKEN', '')
        if not token:
            raise Failure('GITHUB_TOKEN is not set')
        api = Api(Transport(token), env.get('GITHUB_REPOSITORY') or REPOSITORY)
        facts = read_facts(api, git_show, git_head(), (env.get('INPUT_VERSION') or '').strip(),
                           env.get('RDY_RELEASE_CONTROLLER_APP_ID', ''))
        plan = decide(facts)
        if args.summary:
            with open(args.summary, 'a', encoding='utf-8') as out:
                out.write(render_summary(plan))
    except (Failure, OSError, ValueError, subprocess.SubprocessError) as err:
        print('release advance: ' + str(err), file=sys.stderr)
        return 1
    print(json.dumps(plan, indent=2, sort_keys=True))
    return 0


if __name__ == '__main__':
    sys.exit(main())
