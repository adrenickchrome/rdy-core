"""The release gate time: two lines, each one number in three places, and job limits that only stop a hang.

The target is 1,800 s and the ceiling 2,700 s. Each is held here as a literal, in release/gate-budget.json
and in a repository variable (RDY_GATE_TARGET_SECONDS, RDY_GATE_CEILING_SECONDS) that only the founder
sets. The candidate's budget job fails when the three differ. The verdict reads one gate pass: the newest
passing gate attempt at S and the candidate run being signed. Every other run and attempt at S is waste,
reported and never a verdict. Over the target or the ceiling an issue asks for the repair; signing goes on
either way. These tests fail when the file's lines do not add up to the target, when a job limit is under
its line, when a gate run has no clock inside its hang guard, or when a job that reaches the key runs on our
own machines.

Nothing here reaches the network or GitHub. Every identity below is synthetic.
"""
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
# The release gate's two lines. The target is the time we work to: over it, an issue puts the repair first in
# the next plan. Over the ceiling, the breach issue lets only a gate-repair plan start. Signing goes on in
# both cases. Changing either here alone fails these tests; changing it with the budget file fails every
# budget check until the founder sets RDY_GATE_TARGET_SECONDS or RDY_GATE_CEILING_SECONDS to match.
RELEASE_GATE_TARGET_SECONDS = 1800
RELEASE_GATE_CEILING_SECONDS = 2700


def load(name):
    spec = importlib.util.spec_from_file_location(name, ROOT / 'scripts/release' / (name + '.py'))
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module  # the release scripts import each other: one module, one error class
    spec.loader.exec_module(module)
    return module


CANDIDATE = load('candidate')
GITHUB = load('github')
BUDGET = load('gate_budget')
ControllerError = CANDIDATE.ControllerError

V = '0.59.0'
S = '1' * 40
OTHER = '2' * 40
THIRD = '3' * 40
REPO = 'adrenickchrome/rdy-core'
REPO_ID = 1403751388


def listed(run_id, sha=S, branch='rel/' + V, event='push', status='completed', conclusion='success',
           attempt=1, workflow='gate.yml'):
    return GITHUB.ListedRunFact(run_id=run_id, run_attempt=attempt, path='.github/workflows/' + workflow,
                                head_sha=sha, head_branch=branch, event=event, status=status,
                                conclusion=conclusion, html_url='https://github.com/' + REPO + '/actions/runs/'
                                + str(run_id))


class FakeClient(object):
    """Answers workflow_runs from a table keyed by workflow file. Records every query. workflow_run answers
    from `direct` (run id -> fact) first, then from the listed rows; a run in neither is GitHub's 404."""

    def __init__(self, runs=None):
        self.runs = runs or {}
        self.queries = []
        self.direct = {}
        self.single = []

    def workflow_runs(self, workflow_file, **query):
        self.queries.append((workflow_file, query))
        return list(self.runs.get(workflow_file, []))

    def workflow_run(self, run_id):
        self.single.append(run_id)
        if run_id in self.direct:
            return self.direct[run_id]
        for rows in self.runs.values():
            for run in rows:
                if run.run_id == run_id:
                    return run
        raise GITHUB.Absent('workflow run', 'not found', 404)


class GateRun(unittest.TestCase):
    def test_newest_passed_push_run_at_s_on_its_release_branch(self):
        client = FakeClient({'gate.yml': [listed(101), listed(205), listed(150)]})
        self.assertEqual(BUDGET.gate_run(client, V, S), 205)
        self.assertEqual(client.queries, [('gate.yml', {'branch': 'rel/' + V, 'event': 'push', 'head_sha': S,
                                                        'status': 'success'})])

    def test_rows_that_are_not_evidence_are_ignored(self):
        # GitHub filters, and the rows are checked again: another commit, branch or event, a manual run
        # (the hosted proof mode), a failed or a running run never counts as the gate at S.
        rows = [listed(301, sha=OTHER), listed(302, branch='rel/test-1'), listed(303, event='workflow_dispatch'),
                listed(304, conclusion='failure'), listed(305, status='in_progress', conclusion=None),
                listed(306, branch=None)]
        with self.assertRaises(ControllerError) as caught:
            BUDGET.gate_run(FakeClient({'gate.yml': rows}), V, S)
        self.assertEqual(str(caught.exception), 'no gate run passed at ' + S)
        self.assertEqual(BUDGET.gate_run(FakeClient({'gate.yml': rows + [listed(299)]}), V, S), 299)

    def test_no_run_refuses(self):
        with self.assertRaises(ControllerError) as caught:
            BUDGET.gate_run(FakeClient(), V, S)
        self.assertEqual(str(caught.exception), 'no gate run passed at ' + S)

    def test_malformed_version_or_commit_refuses_before_any_read(self):
        for version, commit, reason in (('0.59.1', S, 'the version is not 0.<minor>.0'),
                                        ('v0.59.0', S, 'the version is not 0.<minor>.0'),
                                        (V, 'abc', 'the commit is not a full 40-hex SHA')):
            client = FakeClient()
            with self.assertRaises(ControllerError) as caught:
                BUDGET.gate_run(client, version, commit)
            self.assertEqual(str(caught.exception), reason)
            self.assertEqual(client.queries, [])

    def test_main_writes_the_run_id_to_github_output(self):
        with tempfile.TemporaryDirectory() as folder:
            output = Path(folder) / 'output'
            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                status = BUDGET.main(['gate-run', '--version', V, '--commit', S, '--github-output', str(output)],
                                     environ={}, client=FakeClient({'gate.yml': [listed(7)]}))
            self.assertEqual((status, err.getvalue()), (0, ''))
            self.assertEqual(output.read_text(), 'gate_run_id=7\n')
            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                status = BUDGET.main(['gate-run', '--version', V, '--commit', S], environ={}, client=FakeClient())
            self.assertEqual((status, err.getvalue()), (1, 'gate budget: no gate run passed at ' + S + '\n'))

    def test_main_without_a_token_refuses(self):
        err = io.StringIO()
        with redirect_stdout(io.StringIO()), redirect_stderr(err):
            status = BUDGET.main(['gate-run', '--version', V, '--commit', S], environ={})
        self.assertEqual((status, err.getvalue()), (1, 'gate budget: the GitHub transport has no credentials\n'))


class Reply(object):
    def __init__(self, status, value, headers=None):
        self.status, self.headers, self.body = status, dict(headers or {}), json.dumps(value).encode()


class Transport(object):
    def __init__(self, routes):
        self.routes, self.calls = routes, []

    def request(self, method, path, body=None, limit=None):
        self.calls.append(path)
        reply = self.routes.get(path, Reply(404, {'message': 'Not Found'}))
        return GITHUB.Response(reply.status, reply.headers, reply.body)


def run_row(run_id, **changes):
    row = {'id': run_id, 'run_attempt': 1, 'path': '.github/workflows/gate.yml', 'head_sha': S,
           'head_branch': 'rel/' + V, 'event': 'push', 'status': 'completed', 'conclusion': 'success',
           'html_url': 'https://github.com/' + REPO + '/actions/runs/' + str(run_id),
           'repository': {'id': REPO_ID}, 'head_repository': {'id': REPO_ID}}
    row.update(changes)
    return row


ROOT_PATH = '/repos/' + REPO
REPO_REPLY = Reply(200, {'id': REPO_ID, 'full_name': REPO})
LIST = ROOT_PATH + '/actions/workflows/gate.yml/runs?branch=rel%2F0.59.0&event=push'


class ClientReads(unittest.TestCase):
    def client(self, routes):
        transport = Transport(dict(routes, **{ROOT_PATH: REPO_REPLY}))
        return GITHUB.GitHub(transport, pause=lambda attempt: None), transport

    def test_workflow_runs_quotes_the_query_and_reads_every_row(self):
        page = LIST + '&per_page=100&page=1'
        client, transport = self.client({page: Reply(200, {'total_count': 2, 'workflow_runs': [
            run_row(11), run_row(12, run_attempt=3, conclusion=None, status='in_progress')]})})
        runs = client.workflow_runs('gate.yml', branch='rel/' + V, event='push')
        self.assertEqual([(r.run_id, r.run_attempt, r.conclusion) for r in runs], [(11, 1, 'success'),
                                                                                    (12, 3, None)])
        self.assertIn(page, transport.calls)

    def test_workflow_runs_refuses_rows_from_elsewhere(self):
        page = LIST + '&per_page=100&page=1'
        for row, reason in ((run_row(11, path='.github/workflows/ci.yml'), 'a run is not from gate.yml'),
                            (run_row(11, head_repository={'id': 5}), 'a run is not from rdy-core'),
                            (run_row(11, head_sha='x'), 'the head SHA is malformed')):
            client, _ = self.client({page: Reply(200, {'total_count': 1, 'workflow_runs': [row]})})
            with self.assertRaises(GITHUB.Malformed) as caught:
                client.workflow_runs('gate.yml', branch='rel/' + V, event='push')
            self.assertEqual(str(caught.exception), 'GitHub workflow runs: ' + reason)

    def test_workflow_runs_refuses_a_malformed_query(self):
        client, transport = self.client({})
        for name, query in (('../x.yml', {}), ('gate.yml', {'actor': 'x'}), ('gate.yml', {'branch': ''})):
            with self.assertRaises(ControllerError):
                client.workflow_runs(name, **query)
        self.assertEqual(transport.calls, [])

    def test_attempt_job_times_reads_each_job_queue_start_and_end(self):
        page = ROOT_PATH + '/actions/runs/11/attempts/2/jobs?per_page=100&page=1'

        def job_row(**changes):
            row = {'id': 71, 'run_id': 11, 'run_attempt': 2, 'name': 'Release gate (x86_64-unknown-linux-gnu)',
                   'status': 'completed', 'conclusion': 'success', 'runner_id': 9, 'created_at': at(0),
                   'started_at': at(3), 'completed_at': at(12), 'html_url': 'u', 'head_sha': S}
            row.update(changes)
            return row

        client, transport = self.client({page: Reply(200, {'total_count': 2, 'jobs': [
            job_row(), job_row(id=72, status='queued', conclusion=None, runner_id=None, started_at=None,
                               completed_at=None)]})})
        facts = client.attempt_job_times(11, 2)
        self.assertEqual([(f.job_id, f.runner_id, f.created_at, f.started_at, f.completed_at) for f in facts],
                         [(71, 9, at(0), at(3), at(12)), (72, None, at(0), None, None)])
        self.assertIn(page, transport.calls)
        for change, reason in (({'run_attempt': 1}, 'a job is not from run 11 attempt 2'),
                               ({'started_at': '2026-11-25 10:00'}, 'a job time is not UTC YYYY-MM-DDTHH:MM:SSZ'),
                               ({'created_at': None}, 'the job queue time is malformed'),
                               ({'runner_id': 'x'}, 'the job runner id is malformed')):
            client, _ = self.client({page: Reply(200, {'total_count': 1, 'jobs': [job_row(**change)]})})
            with self.assertRaises(GITHUB.Malformed) as caught:
                client.attempt_job_times(11, 2)
            self.assertEqual(str(caught.exception), 'GitHub job times: ' + reason)


    def test_r6507_workflow_run_reads_one_run(self):
        path = ROOT_PATH + '/actions/runs/11'

        def one_run(**changes):
            row = run_row(11, run_attempt=2, status='in_progress', conclusion=None, workflow_id=81,
                          path='.github/workflows/release-candidate.yml', head_branch='candidate/v' + V,
                          actor={'id': 5001}, triggering_actor={'id': 5002})
            row.update(changes)
            return row

        client, transport = self.client({path: Reply(200, one_run())})
        self.assertEqual(client.workflow_run(11), GITHUB.ListedRunFact(
            run_id=11, run_attempt=2, path='.github/workflows/release-candidate.yml', head_sha=S,
            head_branch='candidate/v' + V, event='push', status='in_progress', conclusion=None,
            html_url='https://github.com/' + REPO + '/actions/runs/11'))
        self.assertEqual(transport.calls, [ROOT_PATH, path])
        for value, reason in ((one_run(id=12), 'the answer is not run 11'),
                              (one_run(id='11'), 'the answer is not run 11'),
                              ([one_run()], 'the answer is malformed'),
                              (one_run(repository={'id': 99}), 'the run is not in rdy-core'),
                              (one_run(head_repository={'id': 99}), 'the run head is a fork'),
                              (one_run(run_attempt=0), 'the run attempt is malformed'),
                              (one_run(workflow_id=None), 'the workflow id is malformed'),
                              (one_run(actor={'id': True}), 'the actor id is malformed'),
                              (one_run(head_sha='abc'), 'the head SHA is malformed')):
            with self.subTest(reason=reason):
                client, _ = self.client({path: Reply(200, value)})
                with self.assertRaises(GITHUB.Malformed) as caught:
                    client.workflow_run(11)
                self.assertEqual(str(caught.exception), 'GitHub workflow run: ' + reason)
        client, _ = self.client({})
        with self.assertRaises(GITHUB.Absent) as caught:
            client.workflow_run(11)
        self.assertEqual(str(caught.exception), 'GitHub workflow run: not found')
        client, transport = self.client({})
        with self.assertRaises(ControllerError) as caught:
            client.workflow_run(True)
        self.assertEqual(str(caught.exception), 'the run id is not a positive integer')
        self.assertEqual(transport.calls, [])


# ---------------------------------------------------------------------------------------------
# One number in three places, and the hard stops
# ---------------------------------------------------------------------------------------------

import yaml  # noqa: E402  test-only, hash-pinned in tests/ci/requirements-release-producers.txt


def workflow(name):
    return yaml.safe_load((WORKFLOWS / name).read_text())


def budget_file():
    return json.loads((ROOT / 'release/gate-budget.json').read_text())


# A push (release evidence) takes the value after `||`; only a manual hosted proof run takes the other.
PUSH_VALUE = {
    '${{ inputs.hosted && 90 || 20 }}': 20,
    '${{ inputs.hosted && 90 || 45 }}': 45,
}
# Job limits only stop a run that hangs; the budget job checks the time. Each job's line of the budget file
# is its target, and its limit is at least that line, so a slow but healthy run finishes.
JOB_LINES = {
    ('gate.yml', 'linux'): 'gate', ('gate.yml', 'macos'): 'gate', ('gate.yml', 'windows'): 'gate',
    ('release-build.yml', 'build-mac'): 'candidate_build',
    ('release-build.yml', 'build-linux'): 'candidate_build',
    ('release-build.yml', 'build-windows'): 'candidate_build',
    ('release-build.yml', 'checker-mac'): 'candidate_build',
    ('release-build.yml', 'checker-linux'): 'candidate_build',
    ('release-build.yml', 'checker-windows'): 'candidate_build',
    ('release-candidate.yml', 'check'): 'candidate_check',
    ('release-candidate.yml', 'assemble'): 'manifest',
    ('release-candidate.yml', 'budget'): 'budget',
    ('release-candidate.yml', 'sign'): 'sign',
    ('release-candidate.yml', 'install-mac'): 'install_check',
    ('release-candidate.yml', 'install-linux'): 'install_check',
    ('release-candidate.yml', 'install-windows'): 'install_check',
}
# The one job after the release gate that has no budget line: the publish job makes the release once every job
# above passed. gate_budget.line_of gives it no line, so no measurement counts it; its limit is a hang guard only.
NO_BUDGET_LINE = {('release-candidate.yml', 'publish'): 15}
HANG_GUARD_MINUTES = {'gate': 45, 'candidate_build': 50, 'candidate_check': 1, 'manifest': 1, 'budget': 1, 'sign': 1,
                      'install_check': 30}


def timeout_seconds(job):
    value = job['timeout-minutes']
    if isinstance(value, str):
        value = PUSH_VALUE[value]
    assert type(value) is int, value
    return 60 * value


def longest_path(doc, skip=()):
    """The longest sum of timeouts along `needs` in one workflow, in seconds, over the jobs not in `skip`."""
    jobs = doc['jobs']
    memo = {}

    def finish(name):
        if name not in memo:
            needs = jobs[name].get('needs', [])
            needs = [needs] if isinstance(needs, str) else needs
            memo[name] = timeout_seconds(jobs[name]) + max([finish(n) for n in needs] or [0])
        return memo[name]
    return max(finish(name) for name in jobs if name not in skip)


class OneNumber(unittest.TestCase):
    def test_the_budget_file_says_the_literal_and_its_lines_add_up_to_it(self):
        value = budget_file()
        self.assertEqual(value, {'schema': 1, 'target_seconds': RELEASE_GATE_TARGET_SECONDS,
                                 'ceiling_seconds': RELEASE_GATE_CEILING_SECONDS, 'lines': {
            'gate': 660, 'candidate_check': 60, 'candidate_build': 720, 'manifest': 60, 'budget': 60, 'sign': 60,
            'install_check': 180}})
        self.assertEqual(sum(value['lines'].values()), RELEASE_GATE_TARGET_SECONDS)
        self.assertEqual(BUDGET.read_budget((ROOT / 'release/gate-budget.json').read_bytes()), value)
        # the budget job reads this file's literals as the third place
        self.assertEqual(BUDGET.control_literals(Path(__file__).read_text()),
                         (RELEASE_GATE_TARGET_SECONDS, RELEASE_GATE_CEILING_SECONDS))

    def test_a_malformed_or_inconsistent_budget_file_refuses(self):
        good = budget_file()
        for change, reason in (
                ({'target_seconds': 1900}, 'the budget lines add up to 1800 s, not the target 1900 s'),
                ({'ceiling_seconds': 1700}, 'the ceiling is under the target'),
                ({'ceiling_seconds': 0}, 'the ceiling is not a number of seconds'),
                ({'schema': 2}, 'the budget file is not schema 1'),
                ({'lines': dict(good['lines'], gate=0)}, 'a budget line is not a number of seconds'),
                ({'lines': {k: v for k, v in good['lines'].items() if k != 'sign'}},
                 'the budget lines are not exactly ' + ', '.join(BUDGET.LINES)),
                ({'extra': 1}, "unknown field 'extra'")):
            with self.subTest(reason=reason):
                with self.assertRaises(ControllerError) as caught:
                    BUDGET.read_budget(json.dumps(dict(good, **change)).encode())
                self.assertEqual(str(caught.exception), reason)

    def test_the_three_places_must_agree(self):
        good = budget_file()
        self.assertEqual(BUDGET.agreed_lines(good, (1800, 2700), '1800', '2700'), (1800, 2700))
        for literals, target, ceiling, reason in (
                ((1800, 2700), '', '2700', 'the repository variable RDY_GATE_TARGET_SECONDS is not set'),
                ((1800, 2700), '1800', '', 'the repository variable RDY_GATE_CEILING_SECONDS is not set'),
                ((1800, 2700), '1800s', '2700',
                 'the repository variable RDY_GATE_TARGET_SECONDS is not a number of seconds'),
                ((1800, 2700), '60', '2700', 'the target differs: release/gate-budget.json 1800 s, '
                                             'tests/ci/test_gate_budget.py 1800 s, RDY_GATE_TARGET_SECONDS 60 s'),
                ((1800, 3600), '1800', '3600', 'the ceiling differs: release/gate-budget.json 2700 s, '
                                               'tests/ci/test_gate_budget.py 3600 s, RDY_GATE_CEILING_SECONDS 3600 s')):
            with self.subTest(reason=reason):
                with self.assertRaises(ControllerError) as caught:
                    BUDGET.agreed_lines(good, literals, target, ceiling)
                self.assertEqual(str(caught.exception), reason)
        with self.assertRaises(ControllerError) as caught:
            BUDGET.control_literals('RELEASE_GATE_TARGET_SECONDS = 1800\n')
        self.assertEqual(str(caught.exception), 'the control test does not hold one RELEASE_GATE_CEILING_SECONDS literal')


class HardStops(unittest.TestCase):
    def test_job_limits_are_hang_guards_at_or_above_their_lines(self):
        lines = budget_file()['lines']
        seen = set()
        for name in ('gate.yml', 'release-build.yml', 'release-candidate.yml'):
            for job_id, job in workflow(name)['jobs'].items():
                with self.subTest(workflow=name, job=job_id):
                    if (name, job_id) in NO_BUDGET_LINE:
                        # a hang guard that no budget line backs: the budget table never counts this job
                        self.assertNotIn((name, job_id), JOB_LINES)
                        self.assertIsNone(BUDGET.line_of(name, job['name']))
                        self.assertEqual(timeout_seconds(job), 60 * NO_BUDGET_LINE[(name, job_id)])
                        seen.add((name, job_id))
                        continue
                    self.assertIn((name, job_id), JOB_LINES)
                    line = JOB_LINES[(name, job_id)]
                    self.assertEqual(timeout_seconds(job), 60 * HANG_GUARD_MINUTES[line])
                    self.assertGreaterEqual(timeout_seconds(job), lines[line])
                    seen.add((name, job_id))
        self.assertEqual(seen, set(JOB_LINES) | set(NO_BUDGET_LINE))
        self.assertEqual(list(NO_BUDGET_LINE), [('release-candidate.yml', 'publish')])

    def test_the_budget_job_not_a_job_limit_holds_the_ceiling(self):
        # The longest path of job limits is longer than the target, so the target never stops a healthy run;
        # the budget job alone reports a release over the ceiling, and no job limit is a budget verdict.
        candidate = workflow('release-candidate.yml')
        # the gate and the builds start together on the push of S; the candidate run follows both
        first = max(longest_path(workflow('gate.yml')), longest_path(workflow('release-build.yml')))
        path = first + longest_path(candidate, skip=('publish',))
        self.assertGreater(path, RELEASE_GATE_CEILING_SECONDS)
        self.assertEqual(longest_path(workflow('release-build.yml')), 3000)
        # check, assemble, budget, sign, the slowest install: the candidate's longest path over the jobs that
        # have a budget line. The publish job runs after all of them and has no line.
        self.assertEqual(longest_path(candidate, skip=('publish',)), 60 + 60 + 60 + 60 + 1800)
        self.assertEqual(longest_path(candidate), 60 + 60 + 60 + 60 + 1800 + 15 * 60)

    def test_every_gate_run_has_the_release_tier_and_a_clock_inside_its_hang_guard(self):
        gate_line = budget_file()['lines']['gate']
        doc = workflow('gate.yml')
        for job_id, job in doc['jobs'].items():
            with self.subTest(job=job_id):
                match = re.fullmatch(r"\$\{\{ inputs\.hosted && '([0-9]+)' \|\| '([0-9]+)' \}\}",
                                     job['env']['GATE_BUDGET_SECS'])
                self.assertIsNotNone(match)
                # The gate's own clock stops a hung run before the job limit, and never before the target.
                self.assertGreater(int(match.group(2)), gate_line)
                self.assertLessEqual(int(match.group(2)), timeout_seconds(job) - 120)
                # The gate's ceiling stops a run past the target but inside the job's hang guard.
                ceiling = re.fullmatch(r"\$\{\{ inputs\.hosted && '([0-9]+)' \|\| '([0-9]+)' \}\}",
                                       job['env']['GATE_CEILING_SECS'])
                self.assertIsNotNone(ceiling)
                self.assertGreaterEqual(int(ceiling.group(2)), int(match.group(2)))
                self.assertLessEqual(int(ceiling.group(2)), timeout_seconds(job) - 120)
                for step in job['steps']:
                    for line in step.get('run', '').splitlines():
                        if 'cargo qa' in line:
                            self.assertIn('--tier release', line)
                            self.assertRegex(line, r'--budget-secs ("\$GATE_BUDGET_SECS"|\$env:GATE_BUDGET_SECS|'
                                                   r'"\$left"|\$left)( |$)')
                            self.assertRegex(line, r'--ceiling-secs ("\$GATE_CEILING_SECS"|\$env:GATE_CEILING_SECS|'
                                                   r'"\$left"|\$left)( |$)')
                    if step.get('env', {}).get('RDY_GATE_MODE') is not None:
                        self.assertEqual(step['env'], {'RDY_QA_HOSTED_CI': '1', 'RDY_GATE_MODE': 'release',
                                                       'RDY_GATE_BUDGET_SECS': '${{ env.GATE_BUDGET_SECS }}'})
                    if '$left' in step.get('run', ''):
                        self.assertRegex(step['run'], r'GATE_CEILING_SECS.*GATE_START')

    def test_no_job_that_reaches_the_key_runs_on_our_machines(self):
        for path in sorted(WORKFLOWS.glob('*.yml')):
            for job_id, job in (yaml.safe_load(path.read_text()).get('jobs') or {}).items():
                with self.subTest(workflow=path.name, job=job_id):
                    reaches = ((job.get('permissions') or {}).get('id-token') == 'write' or 'environment' in job
                               or 'secrets' in job)
                    if reaches:
                        self.assertNotIn('self-hosted', json.dumps(job.get('runs-on')))
                        self.assertNotIn('rdy-gate', json.dumps(job.get('runs-on')))

    def test_sign_waits_on_the_budget_job(self):
        jobs = workflow('release-candidate.yml')['jobs']
        # Sign still starts after the estimate, but only the source check and the assembly gate it: a budget
        # job that fails (an overrun never fails it; a controller error does) never stops the signature.
        self.assertEqual(jobs['sign']['needs'], ['check', 'assemble', 'budget'])
        self.assertEqual(jobs['sign']['if'],
                         "${{ !cancelled() && needs.check.result == 'success' && needs.assemble.result == 'success' }}")
        budget = jobs['budget']
        self.assertEqual(budget['needs'], ['check', 'assemble'])
        self.assertEqual(budget['runs-on'], 'ubuntu-24.04')
        self.assertEqual(budget['permissions'], {'actions': 'read', 'contents': 'read', 'issues': 'write'})
        self.assertNotIn('environment', budget)
        run = budget['steps'][1]
        self.assertEqual(run['id'], 'budget')
        self.assertEqual(run['env'], {'GITHUB_TOKEN': '${{ github.token }}',
                                      'TARGET_SECONDS': '${{ vars.RDY_GATE_TARGET_SECONDS }}',
                                      'CEILING_SECONDS': '${{ vars.RDY_GATE_CEILING_SECONDS }}'})
        self.assertIn('scripts/release/gate_budget.py check --version "$VERSION" --repo "$GITHUB_REPOSITORY"',
                      run['run'])
        self.assertIn('--budget-file release/gate-budget.json --target-variable "$TARGET_SECONDS" '
                      '--ceiling-variable "$CEILING_SECONDS"', run['run'])
        # the estimate names this run and attempt: the candidate being signed
        self.assertIn('--candidate-run-id "$GITHUB_RUN_ID" --candidate-attempt "$GITHUB_RUN_ATTEMPT"', run['run'])
        self.assertNotIn('--final', run['run'])
        self.assertIn('--github-output "$GITHUB_OUTPUT"', run['run'])
        warn, issue = budget['steps'][-2:]
        # A controller failure is a warning on the run page.
        self.assertEqual(warn['if'], 'failure()')
        self.assertEqual(warn['run'], 'echo "::warning::Release timing could not be measured. Signing continues '
                                      'after the required checks pass."')
        # Over the target or the ceiling: one issue, opened or updated by the script; a failed write is a warning.
        self.assertEqual(issue['if'], "steps.budget.outputs.state == 'over_target' || "
                                      "steps.budget.outputs.state == 'over_ceiling'")
        self.assertIn('scripts/release/gate_budget.py issue --version "$VERSION" --repo "$GITHUB_REPOSITORY"',
                      issue['run'])
        self.assertIn('--state "$STATE"', issue['run'])
        self.assertEqual(issue['env']['STATE'], '${{ steps.budget.outputs.state }}')
        self.assertEqual(issue['env']['GH_TOKEN'], '${{ github.token }}')
        self.assertIn('gate-target-issue.md', issue['run'])
        self.assertIn('gate-budget-issue.md', issue['run'])
        # the budget script never runs where the key is, and the override is gone everywhere
        self.assertNotIn('gate_budget', json.dumps(jobs['sign']))
        for job_id, job in jobs.items():
            self.assertEqual('vars.RDY_GATE_' in json.dumps(job), job_id == 'budget', job_id)
        text = (WORKFLOWS / 'release-candidate.yml').read_text()
        for word in ('OVERRIDE', '--override', 'No signature', 'nothing is signed'):
            self.assertNotIn(word, text, word)

    def test_the_guard_watches_the_budget_and_the_files_that_enforce_it(self):
        doc = workflow('budget-guard.yml')
        on = doc.get('on', doc.get(True))
        guarded = ['release/gate-budget.json', 'crates/rdy-qa/gate-allowances.json', 'tests/ci/test_gate_budget.py',
                   'scripts/release/gate_budget.py', 'crates/rdy-qa/src/bin/qa-gate.rs',
                   'crates/rdy-qa/src/gate_steps.rs', '.github/workflows/gate.yml',
                   '.github/workflows/release-build.yml', '.github/workflows/release-candidate.yml',
                   '.github/workflows/budget-guard.yml']
        self.assertEqual(list(on), ['push'])
        self.assertEqual(on['push'], {'paths': guarded})
        job = doc['jobs']['guard']
        self.assertEqual(job['permissions'], {'contents': 'read', 'issues': 'write'})
        self.assertEqual(doc['permissions'], {})
        step = job['steps'][-1]
        self.assertEqual(' '.join(re.search(r'guarded=\(([^)]*)\)', step['run']).group(1).split()), ' '.join(guarded))
        self.assertIn('gh issue create', step['run'])
        self.assertNotIn('continue-on-error', json.dumps(job))


# ---------------------------------------------------------------------------------------------
# The release's gate time
# ---------------------------------------------------------------------------------------------

def at(minute, second=0):
    return '2026-11-25T10:%02d:%02dZ' % (minute, second)


T0 = BUDGET.utc_seconds(at(0))


class TimedClient(FakeClient):
    """workflow_runs from a table, and attempt_job_times from (run id, attempt) -> job tuples
    (status, conclusion, queued at, started at, completed at, runner id[, job name]). A job with no name is
    `job <n>`, its place in the attempt."""

    def __init__(self, runs, attempts):
        FakeClient.__init__(self, runs)
        self.attempts = attempts
        self.read = []
        self.artifacts = {}

    def run_artifacts(self, run_id):
        return list(self.artifacts.get(run_id, []))

    def attempt_job_times(self, run_id, attempt):
        self.read.append((run_id, attempt))
        return [GITHUB.JobTimeFact(run_id * 100 + n, run_id, attempt, (row[6:] or ('job ' + str(n),))[0], row[0],
                                   row[1], row[5], row[2], row[3], row[4])
                for n, row in enumerate(self.attempts[(run_id, attempt)], 1)]


def release(gate=(), security=(), candidate=(), build=()):
    """Runs of one release; each entry is (run id, [the job list of each attempt]) or (run id, [...], {the
    listed() fields of the run, such as its head SHA}). A run is at S unless it names another SHA."""
    runs, attempts = {}, {}
    for workflow_file, branch, entries in (('gate.yml', 'rel/' + V, gate), ('security.yml', 'rel/' + V, security),
                                           ('release-candidate.yml', 'candidate/v' + V, candidate),
                                           ('release-build.yml', 'rel/' + V, build)):
        rows = []
        for entry in entries:
            run_id, tries, fields = entry if len(entry) == 3 else entry + ({},)
            rows.append(listed(run_id, branch=branch, attempt=len(tries), workflow=workflow_file, **fields))
            for n, value in enumerate(tries, 1):
                attempts[(run_id, n)] = value
        runs[workflow_file] = rows
    return TimedClient(runs, attempts)


def job(start, end, conclusion='success', queued=None):
    """One job that a runner ran from `start` to `end` (minutes), queued at `queued` (default: `start`)."""
    return ('completed', conclusion, at(*(queued or start)), at(*start), at(*end), 7)


def done(start, end, conclusion='success', queued=None):
    """An attempt of one job."""
    return [job(start, end, conclusion, queued)]


def ts(seconds):
    """The UTC time `seconds` after T0 (10:00:00)."""
    return BUDGET.utc_text(T0 + seconds)


def named(name, start, end, conclusion='success', queued=None, status='completed', runner=7):
    """One named job, in seconds after T0: run from `start` to `end`, queued at `queued` (default: `start`).
    `end` None is a job still running."""
    return (status, conclusion, ts(start if queued is None else queued), None if start is None else ts(start),
            None if end is None else ts(end), runner, name)


def copied(name, start, end, at_seconds):
    """A job that a rerun of the failed jobs copied into a later attempt: a new creation time, its old times."""
    return named(name, start, end, queued=at_seconds)


MAC_T, LINUX_T, WINDOWS_T = 'aarch64-apple-darwin', 'x86_64-unknown-linux-gnu', 'x86_64-pc-windows-msvc'
TARGETS = (MAC_T, LINUX_T, WINDOWS_T)
CHECK_JOB, MANIFEST_JOB, BUDGET_JOB, SIGN_JOB = ('Candidate source and version', 'Candidate manifest',
                                                 'Release gate budget', 'Sign SHA256SUMS')


def build(target):
    return 'Native candidate (' + target + ')'


def install(target):
    return 'Native install (' + target + ')'


def checker(target):
    return 'Install checker (' + target + ')'


class GateTime(unittest.TestCase):
    def check(self, client, target='1800', ceiling='2700', now=T0 + 3600, commit=S, candidate=None, final=False):
        return BUDGET.check(client, V, commit, budget_file(),
                            (RELEASE_GATE_TARGET_SECONDS, RELEASE_GATE_CEILING_SECONDS), target, ceiling, now,
                            candidate=candidate, final=final)

    def test_two_runs_at_the_same_time_count_once(self):
        # the gate (0:00 to 0:09) and security (0:01 to 0:15) overlap; the candidate runs 0:20 to 0:34, all at S
        client = release(gate=[(1, [done((0,), (9,))], {'sha': S})], security=[(2, [done((1,), (15,))], {'sha': S})],
                         candidate=[(3, [done((20,), (34,))], {'sha': S})])
        record = self.check(client, commit=S)
        # every run at S, security too, is the waste telemetry: their union, once
        self.assertEqual(record['gate_seconds'], 15 * 60 + 14 * 60)
        self.assertEqual(record['retry_seconds'], 15 * 60 + 14 * 60)
        self.assertEqual(record['following_seconds'], 240)
        # the verdict reads the gate pass and the candidate only: security time is telemetry
        self.assertEqual(record['total_seconds'], (9 + 14) * 60 + 240)
        self.assertEqual((record['state'], record['pass'], record['measurement']), ('on_target', True, 'estimate'))
        self.assertEqual([(line['line'], line['seconds']) for line in record['lines']][:1], [('gate', 9 * 60)])
        self.assertEqual([(r['workflow'], r['run_id'], r['attempt']) for r in record['runs']],
                         [('gate.yml', 1, 1), ('security.yml', 2, 1), ('release-candidate.yml', 3, 1)])
        self.assertEqual(client.queries, [('gate.yml', {'branch': 'rel/' + V}), ('security.yml', {'branch': 'rel/' + V}),
                                          ('release-build.yml', {'branch': 'rel/' + V}),
                                          ('release-candidate.yml', {'branch': 'candidate/v' + V})])

    def test_r6201_single_pass_ignores_failed_attempts(self):
        # A 4150-second history at S: a failed gate attempt (0 to 2680 s), its passing rerun (2780 to 3580 s),
        # a candidate attempt whose manifest failed (3590 to 4190 s) and a rerun of the failed jobs that copied
        # the check and the three builds and ran the manifest again; its budget job is running now.
        f = 2680
        first = [named(CHECK_JOB, f + 910, f + 920)] + [named(build(t), f + 920, f + 1500) for t in TARGETS] + [
            named(MANIFEST_JOB, f + 1500, f + 1510, 'failure')]
        second = [copied(CHECK_JOB, f + 910, f + 920, f + 2000)] + [
            copied(build(t), f + 920, f + 1500, f + 2000) for t in TARGETS] + [
            named(MANIFEST_JOB, f + 2000, f + 2010), named(BUDGET_JOB, f + 2010, None, None, status='in_progress')]
        client = release(gate=[(1, [[named('Release gate', 0, f, 'failure')], [named('Release gate', f + 100, f + 900)]])],
                         candidate=[(5, [first, second], {'status': 'in_progress', 'conclusion': None})])
        record = self.check(client, now=T0 + f + 2070, candidate=(5, 2))
        self.assertEqual(record['retry_seconds'], 4150)
        self.assertEqual(record['gate_seconds'], 4150)
        # the selection: gate attempt 2, then the check and builds of candidate attempt 1, the manifest and the
        # running budget job of attempt 2
        self.assertEqual(record['total_seconds'], 800 + 590 + 10 + 60 + 240)
        self.assertEqual(record['total_seconds'], 1700)
        self.assertEqual((record['state'], record['pass'], record['timing_complete']), ('on_target', True, True))
        self.assertEqual(record['gate_run'], {'run_id': 1, 'attempt': 2})
        self.assertEqual(record['candidate_run'], {'run_id': 5, 'attempt': 2})
        picked = [(j['workflow'], j['attempt'], j['name']) for j in record['selected_jobs']]
        self.assertEqual(sorted(picked), sorted(
            [('gate.yml', 2, 'Release gate'), ('release-candidate.yml', 1, CHECK_JOB)]
            + [('release-candidate.yml', 1, build(t)) for t in TARGETS]
            + [('release-candidate.yml', 2, MANIFEST_JOB), ('release-candidate.yml', 2, BUDGET_JOB)]))
        # the copies resolve to the jobs that ran: the ids of attempt 1
        self.assertEqual(sorted(j['job_id'] for j in record['selected_jobs'] if j['attempt'] == 1),
                         [501, 502, 503, 504])
        # the same history under the old all-attempt rule would be over the ceiling
        self.assertGreater(record['retry_seconds'] + record['following_seconds'], RELEASE_GATE_CEILING_SECONDS)

    def test_r6201_parallel_jobs_count_once(self):
        # Three gate jobs at once (0-600, 100-500 and 300-900 s); the third retried a test inside its own
        # interval, which stays one interval. The three builds overlap too.
        gate = [named('Release gate (linux)', 0, 600), named('Release gate (macos)', 100, 500),
                named('Release gate (windows)', 300, 900)]
        cand = [named(CHECK_JOB, 900, 910), named(build(MAC_T), 910, 1300), named(build(LINUX_T), 910, 1200),
                named(build(WINDOWS_T), 950, 1400), named(MANIFEST_JOB, 1400, 1410)]
        record = self.check(release(gate=[(1, [gate])], candidate=[(2, [cand])]))
        self.assertEqual(record['total_seconds'], 900 + 10 + 490 + 10 + 240)
        lines = {line['line']: line for line in record['lines']}
        self.assertEqual((lines['gate']['seconds'], lines['gate']['selected_seconds']), (900, 900))
        self.assertEqual(lines['candidate_build']['selected_seconds'], 490)
        self.assertEqual(BUDGET.union_seconds([(0, 600), (100, 500), (300, 900)]), 900)
        self.assertEqual(record['runs'][0]['seconds'], 900)

    def test_r64012_checker_time_counts_once_under_candidate_build(self):
        # The install checker jobs run beside the builds: their time shows under candidate_build, and a checker
        # inside the build jobs' interval adds no second to the single pass.
        self.assertEqual(BUDGET.line_of('release-candidate.yml', 'Install checker (x86_64-pc-windows-msvc)'),
                         'candidate_build')
        gate = [named('Release gate', 0, 900)]
        builds = [named(CHECK_JOB, 900, 910), named(build(MAC_T), 910, 1300), named(build(LINUX_T), 910, 1200),
                  named(build(WINDOWS_T), 950, 1400)]
        manifest = [named(MANIFEST_JOB, 1400, 1410)]
        inside = [named(checker(MAC_T), 920, 1250), named(checker(LINUX_T), 915, 1100),
                  named(checker(WINDOWS_T), 960, 1390)]
        plain = self.check(release(gate=[(1, [gate])], candidate=[(2, [builds + manifest])]))
        beside = self.check(release(gate=[(1, [gate])], candidate=[(2, [builds + inside + manifest])]))

        def build_line(record):
            return [line for line in record['lines'] if line['line'] == 'candidate_build'][0]['selected_seconds']

        self.assertEqual(beside['total_seconds'], plain['total_seconds'])
        self.assertEqual(build_line(beside), build_line(plain))
        self.assertEqual(build_line(plain), 490)
        self.assertEqual(sorted(j['name'] for j in beside['selected_jobs'] if j['name'].startswith('Install checker (')),
                         sorted(checker(t) for t in TARGETS))
        # an attempt of only the check and build jobs: a checker that ends 30 s after the last build adds 30 s
        alone = self.check(release(gate=[(1, [gate])], candidate=[(2, [builds])]))
        late = self.check(release(gate=[(1, [gate])], candidate=[(2, [builds + [named(checker(WINDOWS_T), 960, 1430)]])]))
        self.assertEqual(late['total_seconds'], alone['total_seconds'] + 30)
        self.assertEqual(build_line(late), build_line(alone) + 30)

    def test_a_cancelled_run_counts_and_a_running_attempt_ends_now(self):
        client = release(gate=[(1, [done((0,), (5,), 'cancelled')], {'conclusion': 'cancelled'}),
                               (2, [done((6,), (15,))])],
                         candidate=[(3, [[('in_progress', None, at(16), at(16), None, 7, BUDGET_JOB)]],
                                     {'status': 'in_progress', 'conclusion': None})])
        record = self.check(client, now=T0 + 25 * 60)
        # every attempt is waste telemetry; a running attempt ends now
        self.assertEqual(record['gate_seconds'], (5 + 9 + 9) * 60)
        self.assertEqual(record['runs'][-1]['ended_at'], at(25))
        self.assertEqual(record['runs'][-1]['result'], 'running')
        # with no candidate named and none passed, the estimate is the gate pass and the allowances
        self.assertEqual((record['total_seconds'], record['candidate_run']), (9 * 60 + 240, None))
        # the running candidate named as the one being signed: its budget job counts to now
        record = self.check(client, now=T0 + 25 * 60, candidate=(3, 1))
        self.assertEqual(record['total_seconds'], (9 + 9) * 60 + 240)

    def test_time_in_the_queue_is_shown_and_not_spent(self):
        # The gate waits 0:00 to 0:20 behind a nightly run on our machine, then runs 0:20 to 0:29. A second job
        # of the same attempt is still queued at "now" (0:31), and a third was skipped and never took a runner.
        client = release(gate=[(1, [[job((20,), (29,), queued=(0,)),
                                     ('queued', None, at(25), None, None, None),
                                     ('completed', 'skipped', at(29), at(29), at(29), None)]])],
                         candidate=[(3, [done((30,), (31,), queued=(29, 30))])])
        record = self.check(client, now=T0 + 31 * 60)
        self.assertEqual(record['gate_seconds'], (9 + 1) * 60)
        self.assertEqual(record['queue_seconds'], (20 + 6) * 60)  # 0:00-0:20 and 0:25-0:31; 0:29:30-0:30 is inside
        gate = record['runs'][0]
        self.assertEqual((gate['jobs'], gate['seconds'], gate['queue_seconds'], gate['result']),
                         (3, 9 * 60, 26 * 60, 'running'))
        self.assertEqual((gate['started_at'], gate['ended_at']), (at(20), at(29)))
        self.assertTrue(record['pass'])
        self.assertIn('Queue time (jobs that waited for a runner; not counted): ' + str(record['queue_seconds']) + ' s.',
                      BUDGET.table(record))

    def test_a_job_cancelled_in_the_queue_spends_nothing(self):
        client = release(gate=[(1, [[('completed', 'cancelled', at(0), at(0), at(40), None)]])])
        record = self.check(client)
        self.assertEqual((record['gate_seconds'], record['queue_seconds'], record['pass']), (0, 40 * 60, True))

    def test_the_union_of_nested_and_touching_intervals(self):
        self.assertEqual(BUDGET.union_seconds([(0, 100), (10, 20), (100, 150), (200, 210)]), 160)
        self.assertEqual(BUDGET.union_seconds([]), 0)

    def test_the_target_and_the_ceiling_are_two_lines(self):
        # 240 s of signing and the install check follow; the gate time is the rest. Every state passes.
        for gate_end, state in (((26,), 'on_target'), ((26, 1), 'over_target'), ((41,), 'over_target'),
                                ((41, 1), 'over_ceiling')):
            with self.subTest(gate_end=gate_end):
                record = self.check(release(gate=[(1, [done((0,), gate_end)])]))
                self.assertEqual(record['state'], state)
                self.assertEqual((record['pass'], record['timing_complete']), (True, True))
                self.assertEqual((record['target_seconds'], record['ceiling_seconds'], record['limit_seconds']),
                                 (1800, 2700, 2700))

    def test_the_table_shows_each_line_against_its_target(self):
        client = release(gate=[(1, [[job((0,), (12,))]])],
                         candidate=[(3, [[('completed', 'success', at(12), at(12), at(13), 7)]])])
        record = self.check(client)
        gate = [line for line in record['lines'] if line['line'] == 'gate'][0]
        self.assertEqual((gate['target_seconds'], gate['seconds'], gate['selected_seconds']), (660, 720, 720))
        self.assertEqual([line['seconds'] for line in record['lines'] if line['line'] in BUDGET.FOLLOWING], [None, None])
        text = BUDGET.table(record)
        self.assertIn('| gate | 660 | 720 (over) |', text)
        self.assertIn('| sign | 60 | after this check |', text)
        # the waste has its own row
        self.assertIn('| waste | - | 780 |', text)
        self.assertIn('Measurement: estimate.', text)
        self.assertIn('Total: ' + str(record['total_seconds']) + ' s. Target 1800 s; ceiling 2700 s.', text)
        self.assertEqual(BUDGET.line_of('release-candidate.yml', 'Native candidate (x86_64-pc-windows-msvc)'),
                         'candidate_build')
        self.assertEqual(BUDGET.line_of('release-candidate.yml', 'Release gate budget'), 'budget')
        self.assertEqual(BUDGET.line_of('release-candidate.yml', 'Sign SHA256SUMS'), 'sign')
        self.assertEqual(BUDGET.line_of('release-candidate.yml', 'Native install (aarch64-apple-darwin)'),
                         'install_check')
        self.assertIsNone(BUDGET.line_of('security.yml', 'Core security'))

    def test_r6201_the_override_is_gone(self):
        # No variable raises the ceiling of one version: over the ceiling is a state, never a stop.
        record = self.check(release(gate=[(1, [done((0,), (50,))])]))
        self.assertEqual((record['state'], record['pass'], record['limit_seconds']), ('over_ceiling', True, 2700))
        self.assertNotIn('override', record)
        for name in ('OVERRIDE_VARIABLE', 'OVERRIDE_RE', 'BREACH_EXIT', 'override_for'):
            self.assertFalse(hasattr(BUDGET, name), name)
        source = (ROOT / 'scripts/release/gate_budget.py').read_text()
        for word in ('RDY_GATE_BUDGET_OVERRIDE', '--override', 'No signature', 'nothing is signed', 'exit 31'):
            self.assertNotIn(word, source, word)
        with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit) as caught:
                BUDGET.main(['check', '--version', V, '--repo', REPO, '--commit', S, '--budget-file',
                             str(ROOT / 'release/gate-budget.json'), '--target-variable', '1800',
                             '--ceiling-variable', '2700', '--override', V + ':4000', '--out', '/nonexistent/x'],
                            environ={}, client=release())
        self.assertEqual(caught.exception.code, 2)

    def test_a_rerun_of_the_failed_jobs_counts_the_copied_jobs_once(self):
        # Attempt 1: the build runs 0:00 to 0:10 and the budget job fails 0:11 to 0:12. At 0:30 a rerun of the
        # failed jobs copies the build into attempt 2 (queued 0:30, with its old times) and runs the budget again.
        client = release(candidate=[(3, [[job((0,), (10,)), job((11,), (12,), 'failure')],
                                         [job((0,), (10,), queued=(30,)), job((31,), (32,))]])])
        record = self.check(client)
        self.assertEqual(record['gate_seconds'], (10 + 1 + 1) * 60)
        self.assertEqual(record['queue_seconds'], 0)
        rerun = record['runs'][1]
        self.assertEqual((rerun['attempt'], rerun['jobs'], rerun['seconds'], rerun['result']), (2, 2, 60, 'success'))
        # the selected attempt is 2: the copy counts once, as the job of attempt 1 that ran it
        self.assertEqual([(j['attempt'], j['job_id'], j['seconds']) for j in record['selected_jobs']],
                         [(1, 301, 600), (2, 302, 60)])
        self.assertEqual(record['candidate_run'], {'run_id': 3, 'attempt': 2})
        # in the first attempt, the same times are clock skew: the job counts and waited no time
        client = release(gate=[(1, [done((0,), (1,))])], candidate=[(3, [[job((0,), (10,), queued=(30,))]])])
        record = self.check(client)
        self.assertEqual((record['gate_seconds'], record['queue_seconds'], record['timing_complete']),
                         (10 * 60, 0, True))

    def test_a_run_of_another_branch_or_a_backward_attempt_refuses(self):
        # A job that ran and ended before it started is invalid time: left out, and the measurement incomplete.
        client = release(gate=[(1, [done((5,), (4,))])])
        record = self.check(client)
        self.assertEqual((record['state'], record['pass'], record['timing_complete']), (None, None, False))
        self.assertEqual((record['invalid_time_jobs'], record['gate_seconds']), ([101], 0))
        # a missing timestamp is still a controller error
        client = release(gate=[(1, [[('completed', 'success', at(0), at(1), None, 7)]])])
        with self.assertRaises(ControllerError) as caught:
            self.check(client)
        self.assertEqual(str(caught.exception), 'job 101 completed with no end time')
        client = release(gate=[(1, [done((0,), (4,))])])
        client.runs['gate.yml'] = [listed(1, branch='main')]
        with self.assertRaises(ControllerError) as caught:
            self.check(client)
        self.assertEqual(str(caught.exception), 'GitHub listed a gate.yml run of another branch')

    def test_r6201_copied_jobs_and_clock_skew(self):
        # Gate attempt 1: A ran 0-300 s; B failed 0-200 s. Attempt 2, a rerun of the failed jobs made at 1000 s:
        # A is a copy with its old times; B ran 1000-1200 s but GitHub created it 5 s after it started; C was
        # cancelled in the queue; D was skipped, took no runner, and GitHub gave it an end one second before its
        # start (the real case of a skipped sign job).
        first = [named('A', 0, 300), named('B', 0, 200, 'failure')]
        second = [copied('A', 0, 300, 1000), named('B', 1000, 1200, queued=1005),
                  named('C', 1000, 1100, 'cancelled', runner=None),
                  ('completed', 'skipped', ts(1200), ts(1201), ts(1200), None, 'D')]
        client = release(gate=[(1, [first, second])])
        record = self.check(client)
        self.assertEqual((record['timing_complete'], record['invalid_time_jobs'], record['state']),
                         (True, [], 'on_target'))
        self.assertEqual(record['total_seconds'], 300 + 200 + 240)
        self.assertEqual([(j['attempt'], j['job_id'], j['name']) for j in record['selected_jobs']],
                         [(1, 101, 'A'), (2, 102, 'B')])
        # attempt 2's own time is B alone: the copy is attempt 1's
        self.assertEqual([r['seconds'] for r in record['runs']], [300, 200])
        self.assertEqual(record['retry_seconds'], 500)
        # C waited 100 s; B's skew waits nothing; D adds no run time
        self.assertEqual(record['queue_seconds'], 100)
        # a job that ran and ended before it started: left out, listed, and the report cannot claim a state
        second[1] = named('B', 1100, 1050, queued=1000)
        record = self.check(release(gate=[(1, [first, second])]))
        self.assertEqual((record['timing_complete'], record['state'], record['pass']), (False, None, None))
        self.assertEqual(record['invalid_time_jobs'], [102])
        self.assertEqual([j['name'] for j in record['selected_jobs']], ['A'])
        self.assertIn('Timing incomplete', BUDGET.table(record))
        # a copy with no earlier run of its job is missing evidence
        record = self.check(release(gate=[(1, [[named('Z', 0, 10)], [copied('A', 0, 300, 1000)]])]))
        self.assertEqual((record['timing_complete'], record['state']), (False, None))
        self.assertEqual(record['missing_evidence'], [{'workflow': 'gate.yml', 'job': 'A',
                                                       'reason': 'a copied job has no earlier run'}])

    def final_release(self, install_attempts=None, windows_rerun=None):
        """A candidate run 5 at S whose attempt 1 ran every job and failed the Windows install, and whose
        attempt 2 (a rerun of the failed jobs at 2000 s) copied the rest and ran the Windows install again."""
        gate = [named('Release gate (linux)', 0, 600)]
        first = ([named(CHECK_JOB, 610, 620), named(build(MAC_T), 620, 1200), named(build(LINUX_T), 620, 1100),
                  named(build(WINDOWS_T), 620, 1300), named(MANIFEST_JOB, 1300, 1310), named(BUDGET_JOB, 1310, 1320),
                  named(SIGN_JOB, 1320, 1330), named(install(MAC_T), 1330, 1500),
                  named(install(LINUX_T), 1330, 1450), named(install(WINDOWS_T), 1330, 1600, 'failure')])
        second = [copied(row[6], BUDGET.utc_seconds(row[3]) - T0, BUDGET.utc_seconds(row[4]) - T0, 2000)
                  for row in first[:-1]]
        second.append(windows_rerun or named(install(WINDOWS_T), 2000, 2200))
        attempts = install_attempts or [first, second]
        return release(gate=[(1, [gate])], candidate=[(5, attempts)])

    def test_r6201_final_report_uses_actual_sign_and_install(self):
        client = self.final_release()
        # the estimate never reads sign or install time: it uses the allowances and says so
        record = self.check(client, candidate=(5, 2))
        self.assertEqual((record['measurement'], record['following_seconds']), ('estimate', 240))
        self.assertEqual(record['total_seconds'], 600 + 10 + 680 + 10 + 10 + 240)
        self.assertNotIn(SIGN_JOB, [j['name'] for j in record['selected_jobs']])
        self.assertEqual([line['selected_seconds'] for line in record['lines'] if line['line'] in BUDGET.FOLLOWING],
                         [None, None])
        # the final report reads the sign job and the three install jobs, once each, at the attempts that ran them
        record = self.check(client, candidate=(5, 2), final=True)
        self.assertEqual((record['measurement'], record['following_seconds'], record['timing_complete']),
                         ('final', 0, True))
        self.assertEqual(record['total_seconds'], 600 + 10 + 680 + 10 + 10 + 10 + 170 + 200)
        self.assertEqual(record['state'], 'on_target')
        picked = [(j['name'], j['attempt']) for j in record['selected_jobs'] if j['name'] in
                  (SIGN_JOB,) + tuple(install(t) for t in TARGETS)]
        self.assertEqual(sorted(picked), sorted([(SIGN_JOB, 1), (install(MAC_T), 1), (install(LINUX_T), 1),
                                                 (install(WINDOWS_T), 2)]))
        self.assertEqual(len(record['selected_jobs']), len({(j['run_id'], j['job_id']) for j in record['selected_jobs']}))
        lines = {line['line']: line for line in record['lines']}
        self.assertEqual((lines['sign']['selected_seconds'], lines['install_check']['selected_seconds']), (10, 370))
        self.assertIn('Measurement: final.', BUDGET.table(record))
        # a failed install (attempt 1), a missing one, or one with invalid time leaves the final report incomplete
        record = self.check(client, candidate=(5, 1), final=True)
        self.assertEqual((record['timing_complete'], record['state'], record['pass']), (False, None, None))
        self.assertEqual(record['missing_evidence'], [{'workflow': 'release-candidate.yml', 'job': install(WINDOWS_T),
                                                       'reason': 'did not pass'}])
        client = self.final_release()
        client.attempts[(5, 2)] = client.attempts[(5, 2)][:-1]
        record = self.check(client, candidate=(5, 2), final=True)
        self.assertEqual(record['missing_evidence'], [{'workflow': 'release-candidate.yml', 'job': install(WINDOWS_T),
                                                       'reason': 'missing'}])
        self.assertIsNone(record['state'])
        record = self.check(self.final_release(windows_rerun=named(install(WINDOWS_T), 2200, 2100, queued=2000)),
                            candidate=(5, 2), final=True)
        self.assertEqual((record['timing_complete'], record['invalid_time_jobs'], record['state']),
                         (False, [510], None))
        # the candidate named must be a run of this version at S, with that attempt
        for candidate, reason in (((6, 1), 'candidate run 6 is not a release-candidate.yml run of v' + V),
                                  ((5, 3), 'candidate run 5 has no attempt 3')):
            with self.assertRaises(ControllerError) as caught:
                self.check(self.final_release(), candidate=candidate, final=True)
            self.assertEqual(str(caught.exception), reason)
        client = self.final_release()
        client.runs['release-candidate.yml'] = [listed(5, sha=OTHER, branch='candidate/v' + V, attempt=2,
                                                       workflow='release-candidate.yml')]
        with self.assertRaises(ControllerError) as caught:
            self.check(client, candidate=(5, 2), final=True)
        self.assertEqual(str(caught.exception), 'candidate run 5 is not at the release commit')
        # the workflow: three install jobs, one per release target, each after a successful signature
        jobs = workflow('release-candidate.yml')['jobs']
        names = {job_id: job['name'] for job_id, job in jobs.items() if job['name'].startswith('Native install (')}
        self.assertEqual(sorted(names.values()), sorted(install(t) for t in TARGETS))
        for job_id in names:
            self.assertIn('sign', jobs[job_id]['needs'])
            self.assertEqual(jobs[job_id]['if'], "${{ !cancelled() && needs.sign.result == 'success' }}")

    def test_r6507_a_named_run_is_read_directly(self):
        # GitHub's listing by branch can omit the run being signed; the run read by its id is the evidence.
        for final in (False, True):
            with self.subTest(final=final):
                holds = self.final_release()
                expected = self.check(holds, candidate=(5, 2), final=final)
                omits = self.final_release()
                omits.direct[5] = omits.runs['release-candidate.yml'][0]
                omits.runs['release-candidate.yml'] = []
                record = self.check(omits, candidate=(5, 2), final=final)
                self.assertEqual(record, expected)
                self.assertEqual(record['candidate_run'], {'run_id': 5, 'attempt': 2})
                self.assertEqual(omits.single, [5])
                # a listing that holds the run counts it once, and the listing queries stay as they were
                self.assertEqual(sorted(omits.read), sorted(holds.read))
                self.assertEqual(omits.queries, holds.queries)
        # a listing row older than the run read by its id gives way to it: the attempt being signed exists
        stale = self.final_release()
        stale.direct[5] = stale.runs['release-candidate.yml'][0]
        stale.runs['release-candidate.yml'] = [listed(5, branch='candidate/v' + V, attempt=1,
                                                      workflow='release-candidate.yml')]
        self.assertEqual(self.check(stale, candidate=(5, 2), final=True),
                         self.check(self.final_release(), candidate=(5, 2), final=True))
        # without a run id nothing is read by id: the newest successful run comes from the listing
        client = self.final_release()
        self.assertEqual(self.check(client)['candidate_run'], {'run_id': 5, 'attempt': 2})
        self.assertEqual(client.single, [])

    def test_r6507_a_named_run_must_match_path_branch_and_commit(self):
        not_ours = 'candidate run 5 is not a release-candidate.yml run of v' + V
        not_at_s = 'candidate run 5 is not at the release commit'

        def fact(**changes):
            fields = dict({'branch': 'candidate/v' + V, 'attempt': 2, 'workflow': 'release-candidate.yml'}, **changes)
            return listed(5, **fields)

        for wrong, reason in ((fact(workflow='gate.yml'), not_ours),
                              (fact(workflow='release-candidate.yml@main'), not_ours),
                              (fact(branch='candidate/v0.58.0'), not_ours),
                              (fact(branch='rel/' + V), not_ours),
                              (fact(branch=None), not_ours),
                              (fact(sha=OTHER), not_at_s),
                              (None, not_ours)):
            with self.subTest(wrong=wrong):
                client = self.final_release()
                if wrong is None:
                    client.runs['release-candidate.yml'] = []  # no run has this id
                else:
                    client.direct[5] = wrong  # the listing holds a good row: the run read by its id decides
                with self.assertRaises(ControllerError) as caught:
                    self.check(client, candidate=(5, 2), final=True)
                self.assertEqual(str(caught.exception), reason)
                self.assertEqual(client.read, [])

    def test_r6201_final_needs_the_candidate_pair(self):
        def refused(extra):
            stderr = io.StringIO()
            client = release(gate=[(1, [done((0,), (9,))])])
            with redirect_stdout(io.StringIO()), redirect_stderr(stderr):
                status = BUDGET.main(['check', '--version', V, '--repo', REPO, '--commit', S, '--budget-file',
                                      str(ROOT / 'release/gate-budget.json'), '--target-variable', '1800',
                                      '--ceiling-variable', '2700', '--out', '/nonexistent/x'] + extra,
                                     environ={}, client=client)
            self.assertEqual(client.queries, [])
            return status, stderr.getvalue()
        self.assertEqual(refused(['--final']),
                         (1, 'gate budget: pass candidate-run-id and candidate-attempt with --final\n'))
        for extra in (['--candidate-run-id', '5'], ['--candidate-attempt', '2'],
                      ['--candidate-run-id', '5', '--final']):
            self.assertEqual(refused(extra), (1, 'gate budget: pass candidate-run-id and candidate-attempt together\n'))
        for extra in (['--candidate-run-id', '0', '--candidate-attempt', '1'],
                      ['--candidate-run-id', 'x', '--candidate-attempt', '1'],
                      ['--candidate-run-id', '5', '--candidate-attempt', '65'],
                      ['--candidate-run-id', '5', '--candidate-attempt', '0']):
            with self.subTest(extra=extra):
                with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                    with self.assertRaises(SystemExit) as caught:
                        refused(extra)
                self.assertEqual(caught.exception.code, 2)

    def test_r611_counts_only_s(self):
        # Runs at two earlier commits of the same version branch (one of them at the same time as the runs at S)
        # are left out of every sum and listed with their SHA; the runs at S count as before.
        client = release(gate=[(100, [done((0,), (20,))], {'sha': OTHER}), (12, [done((30,), (39,))])],
                         security=[(9, [done((0,), (10,))], {'sha': THIRD}), (13, [done((30,), (40,))])],
                         candidate=[(14, [done((41,), (51,))])])
        record = self.check(client, commit=S)
        self.assertEqual(record['commit'], S)
        self.assertEqual([(r['workflow'], r['run_id'], r['attempt']) for r in record['runs']],
                         [('gate.yml', 12, 1), ('security.yml', 13, 1), ('release-candidate.yml', 14, 1)])
        # numeric order: 9 before 100
        self.assertEqual(record['excluded_runs'], [
            {'run_id': 9, 'head_sha': THIRD, 'reason': 'different release commit'},
            {'run_id': 100, 'head_sha': OTHER, 'reason': 'different release commit'}])
        self.assertEqual(record['gate_seconds'], (10 + 10) * 60)
        # the verdict: the gate pass at S (9 min) and the candidate (10 min); security is telemetry
        self.assertEqual(record['total_seconds'], 19 * 60 + 240)
        self.assertEqual(record['queue_seconds'], 0)
        self.assertEqual([(line['line'], line['seconds']) for line in record['lines']][:3],
                         [('gate', 9 * 60), ('candidate_check', 0), ('candidate_build', 0)])
        # an excluded run's jobs are never read
        self.assertEqual(sorted(client.read), [(12, 1), (13, 1), (14, 1)])
        # the listing is read as before: every run of each branch, and GitHub does not filter by SHA
        self.assertEqual(client.queries, [('gate.yml', {'branch': 'rel/' + V}), ('security.yml', {'branch': 'rel/' + V}),
                                          ('release-build.yml', {'branch': 'rel/' + V}),
                                          ('release-candidate.yml', {'branch': 'candidate/v' + V})])
        # with no run at S, nothing counts, every run is listed as excluded, and with no gate pass the
        # measurement is incomplete
        record = self.check(release(gate=[(100, [done((0,), (20,))], {'sha': OTHER})]), commit=S)
        self.assertEqual((record['gate_seconds'], record['runs'], record['state']), (0, [], None))
        self.assertEqual([r['run_id'] for r in record['excluded_runs']], [100])
        self.assertEqual(record['missing_evidence'], [{'workflow': 'gate.yml', 'job': None,
                                                       'reason': 'no gate run passed at the release commit'}])
        # exclusion does not hide a malformed listing: another branch or too many attempts at an old SHA refuses
        client = release(gate=[(12, [done((0,), (4,))])])
        client.runs['gate.yml'].append(listed(100, sha=OTHER, branch='main'))
        with self.assertRaises(ControllerError) as caught:
            self.check(client)
        self.assertEqual(str(caught.exception), 'GitHub listed a gate.yml run of another branch')
        client = release(gate=[(12, [done((0,), (4,))])])
        client.runs['gate.yml'].append(listed(100, sha=OTHER, attempt=BUDGET.ATTEMPTS_MAX + 1))
        with self.assertRaises(ControllerError) as caught:
            self.check(client)
        self.assertEqual(str(caught.exception), 'run 100 has more than 64 attempts')

    def test_r6201_failed_and_cancelled_attempts_at_s_are_waste(self):
        # At S: a gate run that failed, was cancelled, then passed (three attempts); a manual security run that
        # failed; a candidate run still running at now (0:30). A failed gate run at an earlier commit is left out.
        client = release(gate=[(19, [done((0,), (25,), 'failure')], {'sha': OTHER}),
                               (20, [done((0,), (8,), 'failure'), done((10,), (12,), 'cancelled'),
                                     done((14,), (20,))])],
                         security=[(21, [done((21,), (23,), 'failure')],
                                    {'event': 'workflow_dispatch', 'conclusion': 'failure'})],
                         candidate=[(22, [[('in_progress', None, at(25), at(25), None, 7)]],
                                     {'status': 'in_progress', 'conclusion': None})])
        record = self.check(client, now=T0 + 30 * 60, commit=S)
        self.assertEqual([(r['run_id'], r['attempt'], r['seconds'], r['result']) for r in record['runs']],
                         [(20, 1, 8 * 60, 'failure'), (20, 2, 2 * 60, 'failure'), (20, 3, 6 * 60, 'success'),
                          (21, 1, 2 * 60, 'failure'), (22, 1, 5 * 60, 'running')])
        # every attempt is waste: telemetry only
        self.assertEqual(record['gate_seconds'], (8 + 2 + 6 + 2 + 5) * 60)
        self.assertEqual(record['retry_seconds'], (8 + 2 + 6 + 2 + 5) * 60)
        self.assertEqual(record['runs'][-1]['ended_at'], at(30))
        self.assertEqual([line['seconds'] for line in record['lines'] if line['line'] == 'gate'], [16 * 60])
        # the verdict reads the passing third attempt only
        self.assertEqual(record['gate_run'], {'run_id': 20, 'attempt': 3})
        self.assertEqual(record['total_seconds'], 6 * 60 + 240)
        self.assertEqual([line['selected_seconds'] for line in record['lines'] if line['line'] == 'gate'], [6 * 60])
        self.assertEqual(record['excluded_runs'], [{'run_id': 19, 'head_sha': OTHER,
                                                    'reason': 'different release commit'}])
        self.assertNotIn((19, 1), client.read)

    def test_r611_old_sha_does_not_supply_gate_evidence(self):
        # The gate evidence is still the newest passed push run at S: a newer passed run at an earlier commit of
        # the same version is not evidence, and its time is not this release's.
        rows = [listed(43, sha=OTHER), listed(41, conclusion='failure')]
        with self.assertRaises(ControllerError) as caught:
            BUDGET.gate_run(FakeClient({'gate.yml': rows}), V, S)
        self.assertEqual(str(caught.exception), 'no gate run passed at ' + S)
        client = FakeClient({'gate.yml': rows + [listed(42)]})
        self.assertEqual(BUDGET.gate_run(client, V, S), 42)
        self.assertEqual(client.queries, [('gate.yml', {'branch': 'rel/' + V, 'event': 'push', 'head_sha': S,
                                                        'status': 'success'})])
        client = release(gate=[(43, [done((0,), (30,))], {'sha': OTHER}),
                               (41, [done((31,), (35,), 'failure')], {'conclusion': 'failure'}),
                               (42, [done((36,), (40,))])])
        record = self.check(client, commit=S)
        self.assertEqual([r['run_id'] for r in record['runs']], [41, 42])
        self.assertEqual(record['gate_seconds'], (4 + 4) * 60)
        self.assertEqual([line['seconds'] for line in record['lines'] if line['line'] == 'gate'], [8 * 60])
        self.assertEqual(record['state'], 'on_target')
        self.assertEqual([(r['run_id'], r['head_sha']) for r in record['excluded_runs']], [(43, OTHER)])
        # the same runs counted against the earlier commit give that commit's time only
        record = self.check(client, commit=OTHER)
        self.assertEqual((record['commit'], [r['run_id'] for r in record['runs']]), (OTHER, [43]))
        self.assertEqual([r['run_id'] for r in record['excluded_runs']], [41, 42])
        self.assertEqual(record['gate_seconds'], 30 * 60)


# The job records of release 0.68.0 at S 590465c6 as GitHub keeps them: gate run 47667774369, its security run
# and candidate run 47669594554, attempt 1 each. Each job is (name, queued, started, ended, conclusion, runner).
V68, S68 = '0.68.0', '590465c6cd8b13d4486f8953ecf173bef6370a93'
GATE68, SECURITY68, CANDIDATE68 = 47667774369, 47667774294, 47669594554


def at68(clock):
    return '2026-12-06T' + clock + 'Z'


GATE68_JOBS = [
    ('Release gate (x86_64-unknown-linux-gnu)', '15:34:43', '15:34:44', '15:46:00', 'success', 26),
    ('Release gate (aarch64-apple-darwin)', '15:34:43', '15:34:44', '15:46:53', 'success', 23),
    ('Release gate (x86_64-pc-windows-msvc)', '15:34:43', '15:34:44', '15:49:22', 'success', 25),
]
SECURITY68_JOBS = [
    ('CodeQL (actions)', '15:34:43', '15:34:44', '15:35:21', 'success', 1000002542),
    ('Dependency, secret and workflow policy', '15:34:43', '15:34:45', '15:35:10', 'success', 1000002543),
    ('CodeQL (rust)', '15:34:43', '15:34:45', '15:45:55', 'success', 1000002544),
    ('Pull request dependency delta', '15:34:43', '15:34:43', '15:34:42', 'skipped', None),
    ('Core security', '15:45:55', '15:45:58', '15:46:01', 'success', 1000002545),
]
CANDIDATE68_JOBS = [
    ('Candidate source and version', '15:52:45', '15:52:48', '15:53:02', 'success', 1000002552),
    ('Native candidate (aarch64-apple-darwin)', '15:53:03', '15:53:05', '16:07:02', 'success', 1000002554),
    ('Native candidate (x86_64-unknown-linux-gnu)', '15:53:03', '15:53:04', '16:02:42', 'success', 1000002555),
    ('Install checker (x86_64-unknown-linux-gnu)', '15:53:03', '15:53:04', '16:04:19', 'success', 1000002556),
    ('Install checker (aarch64-apple-darwin)', '15:53:03', '15:53:05', '16:01:15', 'success', 1000002558),
    ('Install checker (x86_64-pc-windows-msvc)', '15:53:03', '15:53:04', '16:04:36', 'success', 1000002557),
    ('Native candidate (x86_64-pc-windows-msvc)', '15:53:03', '15:53:05', '16:11:03', 'success', 1000002553),
    ('Candidate manifest', '16:11:03', '16:11:06', '16:11:22', 'success', 1000002565),
    ('Release gate budget', '16:11:22', '16:11:24', '16:11:37', 'success', 1000002566),
    ('Sign SHA256SUMS', '16:11:37', '16:11:41', '16:12:12', 'success', 1000002567),
    ('Native install (x86_64-unknown-linux-gnu)', '16:12:12', '16:12:14', '16:12:24', 'success', 1000002568),
    ('Native install (x86_64-pc-windows-msvc)', '16:12:12', '16:12:14', '16:12:45', 'success', 1000002569),
    ('Native install (aarch64-apple-darwin)', '16:12:12', '16:12:15', '16:12:43', 'success', 1000002570),
]


def replay68(candidate_jobs):
    """A client that answers with the 0.68.0 records; `candidate_jobs` are the candidate attempt's tuples."""
    def rows(jobs):
        return [('completed', conclusion, at68(queued), at68(started), at68(ended), runner, name)
                for name, queued, started, ended, conclusion, runner in jobs]

    runs = {'gate.yml': [listed(GATE68, sha=S68, branch='rel/' + V68)],
            'security.yml': [listed(SECURITY68, sha=S68, branch='rel/' + V68, workflow='security.yml')],
            'release-candidate.yml': [listed(CANDIDATE68, sha=S68, branch='candidate/v' + V68,
                                             workflow='release-candidate.yml')]}
    return TimedClient(runs, {(GATE68, 1): rows(GATE68_JOBS), (SECURITY68, 1): rows(SECURITY68_JOBS),
                              (CANDIDATE68, 1): candidate_jobs})


class R690gReplay(unittest.TestCase):
    """The accounting replayed on the 0.68.0 receipts: the published estimate (2,232 s with the 240 s sign and
    install allowance) and the final table, from GitHub's job times alone. Nothing here times anything."""

    def check(self, client, now, final=False):
        return BUDGET.check(client, V68, S68, budget_file(),
                            (RELEASE_GATE_TARGET_SECONDS, RELEASE_GATE_CEILING_SECONDS), '1800', '2700',
                            BUDGET.utc_seconds(at68(now)), candidate=(CANDIDATE68, 1), final=final)

    @staticmethod
    def lines(record):
        return {line['line']: line['selected_seconds'] for line in record['lines']}

    def test_r690g_budget_lines_keep_the_same_accounting(self):
        # The same seven lines, targets, allowances and selection as before this repair.
        self.assertEqual(BUDGET.LINES, ('gate', 'candidate_check', 'candidate_build', 'manifest', 'budget', 'sign',
                                        'install_check'))
        self.assertEqual(budget_file(), {'schema': 1, 'target_seconds': 1800, 'ceiling_seconds': 2700, 'lines': {
            'gate': 660, 'candidate_check': 60, 'candidate_build': 720, 'manifest': 60, 'budget': 60, 'sign': 60,
            'install_check': 180}})
        for name in ('Native candidate (x86_64-pc-windows-msvc)', 'Install checker (x86_64-pc-windows-msvc)'):
            self.assertEqual(BUDGET.line_of('release-candidate.yml', name), 'candidate_build')

        # The estimate the budget job wrote at 16:11:29, while it ran: the nine jobs listed then, sign and
        # install as their 240 s allowance.
        running = [('in_progress', None, at68('16:11:22'), at68('16:11:24'), None, 1000002566, 'Release gate budget')]
        jobs = [('completed', c, at68(q), at68(s), at68(e), r, n) for n, q, s, e, c, r in CANDIDATE68_JOBS[:8]] + running
        estimate = self.check(replay68(jobs), '16:11:29')
        self.assertEqual((estimate['measurement'], estimate['total_seconds'], estimate['following_seconds']),
                         ('estimate', 2232, 240))
        self.assertEqual((estimate['state'], estimate['pass'], estimate['timing_complete']), ('over_target', True, True))
        self.assertEqual(self.lines(estimate), {'gate': 878, 'candidate_check': 14, 'candidate_build': 1079,
                                                'manifest': 16, 'budget': 5, 'sign': None, 'install_check': None})
        # the waste telemetry: every run at S, the security run among them, as one union
        self.assertEqual(estimate['retry_seconds'], 1992)
        self.assertEqual(estimate['gate_run'], {'run_id': GATE68, 'attempt': 1})

        # The union, not the sum: six candidate_build jobs ran 4,350 job-seconds in 1,079 s of wall time, and
        # the Windows native build alone spans 1,078 s of it.
        build_jobs = [j for j in estimate['selected_jobs'] if BUDGET.line_of(j['workflow'], j['name']) == 'candidate_build']
        self.assertEqual(sum(j['seconds'] for j in build_jobs), 4350)
        self.assertEqual({j['name']: j['seconds'] for j in build_jobs if j['name'].startswith('Native candidate')},
                         {'Native candidate (aarch64-apple-darwin)': 837,
                          'Native candidate (x86_64-unknown-linux-gnu)': 578,
                          'Native candidate (x86_64-pc-windows-msvc)': 1078})
        # a cut to the checkers alone leaves the line where it was: Windows is the long pole
        without = [row for row in jobs if not row[6].startswith('Install checker (')]
        self.assertEqual(self.lines(self.check(replay68(without), '16:11:29'))['candidate_build'], 1079)

        # The final table, from the sign job and the three installs that ran.
        final = self.check(replay68([('completed', c, at68(q), at68(s), at68(e), r, n)
                                     for n, q, s, e, c, r in CANDIDATE68_JOBS]), '16:13:00', final=True)
        self.assertEqual((final['measurement'], final['following_seconds'], final['total_seconds']),
                         ('final', 0, 2062))
        self.assertEqual(self.lines(final), {'gate': 878, 'candidate_check': 14, 'candidate_build': 1079,
                                             'manifest': 16, 'budget': 13, 'sign': 31, 'install_check': 31})
        self.assertEqual((final['state'], final['missing_evidence']), ('over_target', []))


# ---------------------------------------------------------------------------------------------
# The build run beside the gate (release-build.yml)
# ---------------------------------------------------------------------------------------------

BUILD_RUN = 5
# (output prefix, job name, artifact name without its attempt), in the order of the outputs
SIX = tuple((kind + '_' + short, name(target), prefix + target)
            for kind, name, prefix in (('build', build, 'rdy-candidate-'), ('checker', checker, 'rdy-checker-'))
            for short, target in (('mac', MAC_T), ('linux', LINUX_T), ('windows', WINDOWS_T)))
NO_BUILD_RUN = 'no build run passed at ' + S


def uploaded(key, attempt, number=None, expired=False):
    """The artifact that job `key` uploaded in `attempt`; its id names the attempt and the job."""
    place = [row[0] for row in SIX].index(key)
    number = 100 * attempt + place + 1 if number is None else number
    return GITHUB.ArtifactFact(artifact_id=number, name=SIX[place][2] + '-a' + str(attempt), size=10,
                               digest='%064x' % number, expired=expired, run_id=BUILD_RUN, repository_id=REPO_ID,
                               head_repository_id=REPO_ID, head_sha=S, sha256=None)


def all_passed(start=0):
    """An attempt that ran and passed all six jobs."""
    return [named(name, start, start + 500) for _, name, _ in SIX]


def build_client(tries=None, artifacts=None, **fields):
    tries = [all_passed()] if tries is None else tries
    client = release(build=[(BUILD_RUN, tries, fields)])
    client.artifacts[BUILD_RUN] = [uploaded(key, 1) for key, _, _ in SIX] if artifacts is None else artifacts
    return client


def outputs(attempt, chosen):
    """The step outputs for a build run of `attempt` whose job `key` is taken from attempt chosen[key]."""
    text = 'build_run_id=' + str(BUILD_RUN) + '\nbuild_run_attempt=' + str(attempt) + '\n'
    for key, _, _ in SIX:
        fact = uploaded(key, chosen.get(key, 1))
        text += key + '_id=' + str(fact.artifact_id) + '\n' + key + '_digest=' + fact.digest + '\n'
    return text


class ap74_t1_BuildRun(unittest.TestCase):
    """`build-run`: the run whose artifacts the candidate signs, and the id and digest of each."""

    def run_build_run(self, client):
        with tempfile.TemporaryDirectory() as folder:
            output = Path(folder) / 'output'
            stdout, stderr = io.StringIO(), io.StringIO()
            with redirect_stdout(stdout), redirect_stderr(stderr):
                status = BUDGET.main(['build-run', '--version', V, '--commit', S, '--github-output', str(output)],
                                     environ={}, client=client)
            return status, stderr.getvalue(), output.read_text() if output.exists() else None

    def refused(self, reason, client):
        self.assertEqual(self.run_build_run(client), (1, 'gate budget: ' + reason + '\n', None))

    def test_ap74_t1_no_candidate_without_a_passing_build_run(self):
        self.assertEqual(self.run_build_run(build_client()), (0, '', outputs(1, {})))
        self.refused(NO_BUILD_RUN, release())
        for fields in ({'conclusion': 'failure'}, {'status': 'in_progress', 'conclusion': None}, {'sha': OTHER}):
            with self.subTest(fields=fields):
                self.refused(NO_BUILD_RUN, build_client(**fields))
        client = build_client()
        client.runs['release-build.yml'] = [listed(BUILD_RUN, branch='main', workflow='release-build.yml')]
        self.refused(NO_BUILD_RUN, client)
        # the check job runs it, and every later job waits on the check job
        jobs = workflow('release-candidate.yml')['jobs']
        step = [step for step in jobs['check']['steps'] if step.get('id') == 'build']
        self.assertEqual(len(step), 1)
        self.assertNotIn('if', step[0])
        self.assertNotIn('continue-on-error', step[0])
        self.assertIn('scripts/release/gate_budget.py build-run', step[0]['run'])
        for name in ('assemble', 'sign', 'install-mac', 'install-linux', 'install-windows', 'publish'):
            needs = jobs[name]['needs']
            self.assertIn('check', needs, name)
        self.assertEqual(jobs['assemble']['needs'], ['check'])
        self.assertNotIn('if', jobs['assemble'])

    def test_ap74_t1_a_dispatched_build_run_is_no_evidence(self):
        self.refused(NO_BUILD_RUN, build_client(event='workflow_dispatch'))
        client = build_client()
        # a newer dispatched run at S changes nothing: the push run stays the evidence
        client.runs['release-build.yml'].append(
            listed(BUILD_RUN + 1, event='workflow_dispatch', workflow='release-build.yml'))
        self.assertEqual(self.run_build_run(client), (0, '', outputs(1, {})))
        self.assertEqual(client.queries, [('release-build.yml', {'branch': 'rel/' + V, 'event': 'push', 'head_sha': S,
                                                                'status': 'success'})])
        self.assertEqual(client.read, [(BUILD_RUN, 1)])

    def test_ap74_t1_a_rerun_of_one_failed_build_takes_each_newest_pass(self):
        # attempt 1 failed the Windows build and its checker; the rerun of the failed jobs copied the other four
        first = [named(name, 0, 500, 'failure' if 'windows' in name else 'success') for _, name, _ in SIX]
        second = [named(name, 1000, 1500) if 'windows' in name else copied(name, 0, 500, 1000) for _, name, _ in SIX]
        later = ('build_windows', 'checker_windows')
        artifacts = [uploaded(key, 1) for key, _, _ in SIX if key not in later] + [uploaded(key, 2) for key in later]
        client = build_client([first, second], artifacts)
        self.assertEqual(self.run_build_run(client), (0, '', outputs(2, dict.fromkeys(later, 2))))

    def test_ap74_t1_a_rerun_of_all_builds_takes_the_new_attempt(self):
        artifacts = [uploaded(key, attempt) for attempt in (1, 2) for key, _, _ in SIX]
        client = build_client([all_passed(), all_passed(1000)], artifacts)
        self.assertEqual(self.run_build_run(client), (0, '', outputs(2, {key: 2 for key, _, _ in SIX})))

    def test_ap74_t1_a_missing_or_double_artifact_is_refused(self):
        good = [uploaded(key, 1) for key, _, _ in SIX]
        for place, (key, job_name, prefix) in enumerate(SIX):
            name = prefix + '-a1'
            without = good[:place] + good[place + 1:]
            with self.subTest(job=key):
                self.refused('build run 5 has no artifact ' + name, build_client(artifacts=without))
                self.refused('build run 5 has more than one artifact ' + name,
                             build_client(artifacts=good + [uploaded(key, 1, number=900)]))
                self.refused('the artifact ' + name + ' of build run 5 has expired',
                             build_client(artifacts=without + [uploaded(key, 1, expired=True)]))
                # a job that no attempt ran and passed has no artifact, whatever bears its name
                for conclusion in ('failure', 'skipped', 'cancelled'):
                    attempt = all_passed()
                    attempt[place] = named(job_name, 0, 500, conclusion)
                    self.refused('no attempt of build run 5 ran and passed ' + job_name, build_client([attempt]))
                attempt = all_passed()
                del attempt[place]
                self.refused('no attempt of build run 5 ran and passed ' + job_name, build_client([attempt]))
        # the newest pass decides: its missing artifact never falls back to an older attempt's
        artifacts = [uploaded(key, attempt) for attempt in (1, 2) for key, _, _ in SIX
                     if (key, attempt) != ('build_mac', 2)]
        self.refused('build run 5 has no artifact ' + SIX[0][2] + '-a2',
                     build_client([all_passed(), all_passed(1000)], artifacts))


# The job records of release 0.73.0 at S d0b20296 as GitHub keeps them: gate run 51669603270 and candidate run
# 51675192423, attempt 1 each, on 2026-12-24. Each job is (name, queued, started, ended).
V73, S73 = '0.73.0', 'd0b202965986f2ddc0f0e698504cb62ab52e6f37'
GATE73, CANDIDATE73, BUILD73 = 51669603270, 51675192423, 51675192000
GATE73_JOBS = [
    ('Release gate (x86_64-pc-windows-msvc)', '21:24:36', '21:24:37', '21:42:59'),
    ('Release gate (x86_64-unknown-linux-gnu)', '21:24:36', '21:24:37', '21:36:46'),
    ('Release gate (aarch64-apple-darwin)', '21:24:36', '21:24:37', '21:36:26'),
]
CANDIDATE73_JOBS = [
    ('Candidate source and version', '22:05:08', '22:05:10', '22:05:16'),
    ('Install checker (aarch64-apple-darwin)', '22:05:16', '22:05:19', '22:15:25'),
    ('Native candidate (x86_64-pc-windows-msvc)', '22:05:16', '22:05:18', '22:23:57'),
    ('Install checker (x86_64-unknown-linux-gnu)', '22:05:16', '22:05:21', '22:12:57'),
    ('Native candidate (x86_64-unknown-linux-gnu)', '22:05:16', '22:05:23', '22:17:04'),
    ('Install checker (x86_64-pc-windows-msvc)', '22:05:16', '22:05:18', '22:23:02'),
    ('Native candidate (aarch64-apple-darwin)', '22:05:16', '22:05:20', '22:18:11'),
    ('Candidate manifest', '22:23:57', '22:23:59', '22:24:13'),
    ('Release gate budget', '22:24:13', '22:24:14', '22:24:27'),
    ('Sign SHA256SUMS', '22:24:27', '22:24:30', '22:24:46'),
    ('Native install (x86_64-pc-windows-msvc)', '22:24:46', '22:24:48', '22:25:12'),
    ('Native install (x86_64-unknown-linux-gnu)', '22:24:46', '22:24:53', '22:25:10'),
    ('Native install (aarch64-apple-darwin)', '22:24:46', '22:24:48', '22:25:08'),
    ('Publish release', '22:25:12', '22:25:15', '22:25:55'),
]


def built_in_73(name):
    return name.startswith(('Native candidate (', 'Install checker ('))


def times73(jobs, earlier=0):
    """The job tuples of `jobs`, each `earlier` seconds before its recorded time."""
    def when(clock):
        return BUDGET.utc_text(BUDGET.utc_seconds('2026-12-24T' + clock + 'Z') - earlier)
    return [('completed', 'success', when(queued), when(started), when(ended), 7, name)
            for name, queued, started, ended in jobs]


def replay73(candidate_jobs, build_jobs=None):
    runs = {'gate.yml': [listed(GATE73, sha=S73, branch='rel/' + V73)],
            'release-candidate.yml': [listed(CANDIDATE73, sha=S73, branch='candidate/v' + V73,
                                             workflow='release-candidate.yml')]}
    attempts = {(GATE73, 1): times73(GATE73_JOBS), (CANDIDATE73, 1): candidate_jobs}
    if build_jobs is not None:
        runs['release-build.yml'] = [listed(BUILD73, sha=S73, branch='rel/' + V73, workflow='release-build.yml')]
        attempts[(BUILD73, 1)] = build_jobs
    return TimedClient(runs, attempts)


class ap74_t1_GateTime(unittest.TestCase):
    def check73(self, client):
        return BUDGET.check(client, V73, S73, budget_file(),
                            (RELEASE_GATE_TARGET_SECONDS, RELEASE_GATE_CEILING_SECONDS), '1800', '2700',
                            BUDGET.utc_seconds('2026-12-24T22:30:00Z'), candidate=(CANDIDATE73, 1), final=True)

    def check(self, client, candidate=None):
        return BUDGET.check(client, V, S, budget_file(),
                            (RELEASE_GATE_TARGET_SECONDS, RELEASE_GATE_CEILING_SECONDS), '1800', '2700', T0 + 7200,
                            candidate=candidate)

    @staticmethod
    def lines(record):
        return {line['line']: line['selected_seconds'] for line in record['lines']}

    def test_ap74_t1_the_0730_times_side_by_side_are_under_the_target(self):
        # the builds moved to the gate's start: they were queued at 22:05:16, the gate's jobs at 21:24:36
        earlier = BUDGET.utc_seconds('2026-12-24T22:05:16Z') - BUDGET.utc_seconds('2026-12-24T21:24:36Z')
        moved = times73([row for row in CANDIDATE73_JOBS if built_in_73(row[0])], earlier)
        rest = times73([row for row in CANDIDATE73_JOBS if not built_in_73(row[0])])
        record = self.check73(replay73(rest, moved))
        self.assertEqual((record['timing_complete'], record['missing_evidence'], record['state']),
                         (True, [], 'on_target'))
        lines = self.lines(record)
        self.assertEqual((lines['gate'], lines['candidate_build']), (1102, 1119))
        # the gate and the builds count once together (1,120 s from the gate's first second to the Windows
        # build's last), then the check, manifest, budget, sign, the slowest install and the publish job
        self.assertEqual(record['total_seconds'], 1120 + 6 + 14 + 13 + 16 + 24 + 40)
        self.assertEqual(record['build_run'], {'run_id': BUILD73, 'attempt': 1})

    def test_ap74_t1_a_rerun_of_a_failed_build_counts_once(self):
        gate = [named('Release gate', 0, 1100)]
        first = [named(build(MAC_T), 0, 700), named(build(LINUX_T), 0, 600), named(build(WINDOWS_T), 0, 650, 'failure'),
                 named(checker(MAC_T), 0, 500), named(checker(LINUX_T), 0, 500), named(checker(WINDOWS_T), 0, 500)]
        second = [copied(row[6], BUDGET.utc_seconds(row[3]) - T0, BUDGET.utc_seconds(row[4]) - T0, 900)
                  for row in first]
        second[2] = named(build(WINDOWS_T), 900, 1500)
        candidate = [named(CHECK_JOB, 1500, 1510), named(MANIFEST_JOB, 1510, 1525), named(BUDGET_JOB, 1525, 1535)]
        client = release(gate=[(1, [gate])], build=[(2, [first, second])], candidate=[(3, [candidate])])
        record = self.check(client, candidate=(3, 1))
        self.assertEqual((record['timing_complete'], record['state']), (True, 'on_target'))
        # 0 to 1,500 s once over the gate and the two build attempts, then the candidate jobs and the allowances
        self.assertEqual(record['total_seconds'], 1500 + 10 + 15 + 10 + 240)
        self.assertEqual(self.lines(record)['candidate_build'], 700 + 600)
        self.assertEqual(record['build_run'], {'run_id': 2, 'attempt': 2})
        picked = sorted((j['name'], j['attempt']) for j in record['selected_jobs']
                        if j['workflow'] == 'release-build.yml')
        self.assertEqual(picked, sorted([(build(MAC_T), 1), (build(LINUX_T), 1), (build(WINDOWS_T), 2)]
                                        + [(checker(t), 1) for t in TARGETS]))
        # the failed attempt is waste, never a part of the pass
        self.assertEqual(record['retry_seconds'], 1500 + 10 + 15 + 10)
        self.assertIn('; builds: run 2 attempt 2.', BUDGET.table(record))
        # before a candidate run exists, the estimate already holds the build run
        record = self.check(release(gate=[(1, [gate])], build=[(2, [first, second])]))
        self.assertEqual((record['total_seconds'], record['candidate_run']), (1500 + 240, None))

    def test_ap74_t1_an_earlier_release_is_still_measured(self):
        # 0.73.0 ran its builds in the candidate run and has no build run: its recorded final count stands
        record = self.check73(replay73(times73(CANDIDATE73_JOBS)))
        self.assertEqual((record['total_seconds'], record['state'], record['timing_complete']),
                         (2334, 'over_target', True))
        self.assertEqual((record['missing_evidence'], record['build_run']), ([], None))
        self.assertEqual(self.lines(record)['candidate_build'], 1119)
        self.assertNotIn('builds:', BUDGET.table(record))
        # a candidate run that ran no build needs the build run: without it the pass is not measured
        rest = times73([row for row in CANDIDATE73_JOBS if not built_in_73(row[0])])
        record = self.check73(replay73(rest))
        self.assertEqual((record['timing_complete'], record['state'], record['pass']), (False, None, None))
        self.assertEqual(record['missing_evidence'], [{'workflow': 'release-build.yml', 'job': None,
                                                       'reason': 'no build run passed at the release commit'}])

    def test_ap74_t1_the_guard_watches_the_new_file(self):
        doc = workflow('budget-guard.yml')
        on = doc.get('on', doc.get(True))
        path = '.github/workflows/release-build.yml'
        self.assertIn(path, on['push']['paths'])
        run = doc['jobs']['guard']['steps'][-1]['run']
        self.assertIn(path, re.search(r'guarded=\(([^)]*)\)', run).group(1).split())


class CheckCommand(unittest.TestCase):
    def run_check(self, client, target='1800', ceiling='2700', extra=()):
        folder = Path(tempfile.mkdtemp())
        self.addCleanup(__import__('shutil').rmtree, str(folder))
        files = {name: folder / name for name in ('summary', 'breach.md', 'target.md', 'output')}
        out = folder / 'b' / 'gate-budget.json'
        stdout, stderr = io.StringIO(), io.StringIO()
        with redirect_stdout(stdout), redirect_stderr(stderr):
            status = BUDGET.main(['check', '--version', V, '--repo', REPO, '--commit', S, '--budget-file',
                                  str(ROOT / 'release/gate-budget.json'), '--target-variable', target,
                                  '--ceiling-variable', ceiling, '--out', str(out),
                                  '--summary', str(files['summary']), '--issue-body', str(files['breach.md']),
                                  '--target-issue-body', str(files['target.md']),
                                  '--github-output', str(files['output'])] + list(extra),
                                 environ={}, client=client, now=T0 + 3600)
        read = lambda path: path.read_text() if path.exists() else None  # noqa: E731
        return dict({name: read(path) for name, path in files.items()}, status=status, stdout=stdout.getvalue(),
                    stderr=stderr.getvalue(), out=read(out))

    def test_on_target_it_passes_silently(self):
        r = self.run_check(release(gate=[(1, [done((0,), (9,))])], candidate=[(3, [done((10,), (22,))])]))
        self.assertEqual((r['status'], r['stderr'], r['breach.md'], r['target.md']), (0, '', None, None))
        self.assertEqual(r['output'], 'state=on_target\n')
        record = json.loads(r['out'])
        self.assertEqual((record['total_seconds'], record['state'], record['pass']), (21 * 60 + 240, 'on_target', True))
        self.assertEqual(r['stdout'], r['summary'])
        self.assertIn('Total: 1500 s. Target 1800 s; ceiling 2700 s.', r['stdout'])

    def test_over_the_target_it_passes_and_writes_the_target_issue(self):
        r = self.run_check(release(gate=[(1, [done((0,), (30,))])]))
        first = ('Single-pass gate time was 2040 s. The target is 1800 s and the ceiling is 2700 s. '
                 'Signing continues.')
        self.assertEqual((r['status'], r['stderr'], r['breach.md']), (0, '', None))
        self.assertEqual(r['output'], 'state=over_target\n')
        self.assertTrue(r['target.md'].startswith(
            first + '\nWaste: every run and attempt on this commit took 1800 s. Waste never stops a release.\n'
            'Put the repair first in the next plan.\n\n## Release gate time: v0.59.0\n'))
        self.assertIn('| gate.yml | [1]', r['target.md'])
        self.assertIn('**' + first + '**', r['summary'])
        self.assertTrue(json.loads(r['out'])['pass'])

    def test_r6201_over_ceiling_still_signs(self):
        # 2461 s of gate and the 240 s allowance: 2701 s, one second over the ceiling.
        r = self.run_check(release(gate=[(1, [[named('Release gate', 0, 2461)]])]))
        first = ('Single-pass gate time was 2701 s. The target is 1800 s and the ceiling is 2700 s. '
                 'Signing continues.')
        self.assertEqual((r['status'], r['stderr'], r['target.md']), (0, '', None))
        self.assertEqual(r['output'], 'state=over_ceiling\n')
        record = json.loads(r['out'])
        self.assertEqual((record['total_seconds'], record['state'], record['pass']), (2701, 'over_ceiling', True))
        self.assertTrue(r['breach.md'].startswith(
            first + '\nWaste: every run and attempt on this commit took 2461 s. Waste never stops a release.\n'
            'Only a gate-repair plan may start until this issue closes.\n\n## Release gate time: v0.59.0\n'))
        self.assertNotIn('Put the repair first', r['breach.md'])
        self.assertIn('| waste | - | 2461 |', r['breach.md'])
        self.assertIn('**' + first + '**', r['summary'])
        # the workflow signs whatever the budget job's result, once the source check and the assembly passed
        sign = workflow('release-candidate.yml')['jobs']['sign']
        condition = sign['if']
        self.assertNotIn('budget', condition)

        def signs(results, cancelled=False):
            match = re.fullmatch(r'\$\{\{ (.*) \}\}', condition)
            for term in match.group(1).split(' && '):
                if term == '!cancelled()':
                    if cancelled:
                        return False
                    continue
                need, want = re.fullmatch(r"needs\.([a-z-]+)\.result == '([a-z]+)'", term).groups()
                if results[need] != want:
                    return False
            return True
        for budget in ('success', 'failure', 'cancelled'):
            self.assertTrue(signs({'check': 'success', 'assemble': 'success', 'budget': budget}), budget)
        self.assertFalse(signs({'check': 'success', 'assemble': 'failure', 'budget': 'success'}))
        self.assertFalse(signs({'check': 'failure', 'assemble': 'success', 'budget': 'success'}))
        self.assertFalse(signs({'check': 'success', 'assemble': 'success', 'budget': 'success'}, cancelled=True))

    def test_a_variable_that_differs_fails_and_writes_the_issue(self):
        # A controller failure exits 1 and writes no record and no issue body: the workflow warns, and signing
        # still depends only on the source check and the assembly.
        for target, ceiling, reason in (('60', '2700', 'the target differs'), ('1800', '1800', 'the ceiling differs')):
            with self.subTest(reason=reason):
                r = self.run_check(release(), target=target, ceiling=ceiling)
                self.assertEqual(r['status'], 1)
                self.assertTrue(r['stderr'].startswith('gate budget: ' + reason))
                self.assertIsNone(r['out'])
                self.assertIsNone(r['output'])
                self.assertIsNone(r['breach.md'])
                self.assertIsNone(r['target.md'])

    def test_r6201_incomplete_timing_writes_no_state(self):
        r = self.run_check(release(gate=[(1, [done((5,), (4,))])]))
        record = json.loads(r['out'])
        self.assertEqual((r['status'], record['state'], record['pass'], record['timing_complete']),
                         (0, None, None, False))
        self.assertEqual(r['output'], 'state=incomplete\n')
        self.assertEqual((r['breach.md'], r['target.md']), (None, None))

    def test_r611_check_commit_reaches_workflow_and_receipt(self):
        # The budget job passes the check job's verified commit; the check job takes it from check-ref.
        jobs = workflow('release-candidate.yml')['jobs']
        self.assertEqual(jobs['check']['outputs']['commit'], '${{ steps.check.outputs.commit }}')
        check_ref = [step for step in jobs['check']['steps'] if step.get('id') == 'check'][0]
        self.assertIn('scripts/release/candidate.py check-ref', check_ref['run'])
        budget = jobs['budget']
        self.assertEqual(budget['env'], {'VERSION': '${{ needs.check.outputs.version }}',
                                         'COMMIT': '${{ needs.check.outputs.commit }}'})
        self.assertIn('check --version "$VERSION" --repo "$GITHUB_REPOSITORY" --commit "$COMMIT" --budget-file',
                      budget['steps'][1]['run'])
        # gate.yml says what is counted
        self.assertIn('The budget job counts every attempt at release commit S on rel/<V>; it excludes earlier '
                      'commits.', ' '.join(line.lstrip('# ') for line in
                                           (WORKFLOWS / 'gate.yml').read_text().splitlines()[:16]))
        # the commit reaches the receipt
        r = self.run_check(release(gate=[(1, [done((0,), (9,))]), (2, [done((0,), (5,))], {'sha': OTHER})]))
        record = json.loads(r['out'])
        self.assertEqual((r['status'], record['commit']), (0, S))
        self.assertEqual(record['excluded_runs'], [{'run_id': 2, 'head_sha': OTHER,
                                                    'reason': 'different release commit'}])
        self.assertEqual(record['gate_seconds'], 9 * 60)
        self.assertIn('Release commit: ' + S + '.', r['stdout'])
        self.assertIn('Runs at another commit (not counted): 1.', r['stdout'])
        # --commit is required, and a malformed one refuses before any read
        args = ['check', '--version', V, '--repo', REPO, '--budget-file', str(ROOT / 'release/gate-budget.json'),
                '--target-variable', '1800', '--ceiling-variable', '2700', '--out', '/nonexistent/x']
        with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit) as caught:
                BUDGET.main(args, environ={}, client=release())
        self.assertEqual(caught.exception.code, 2)
        for commit in ('abc', 'A' * 40, S + '1', ''):
            with self.subTest(commit=commit):
                client = release(gate=[(1, [done((0,), (9,))])])
                stderr = io.StringIO()
                with redirect_stdout(io.StringIO()), redirect_stderr(stderr):
                    status = BUDGET.main(args + ['--commit', commit], environ={}, client=client)
                self.assertEqual((status, stderr.getvalue()), (1, 'gate budget: the commit is not a full 40-hex SHA\n'))
                self.assertEqual(client.queries, [])

    def test_another_repository_refuses(self):
        stderr = io.StringIO()
        with redirect_stdout(io.StringIO()), redirect_stderr(stderr):
            status = BUDGET.main(['check', '--version', V, '--repo', 'someone/else', '--commit', S, '--budget-file',
                                  str(ROOT / 'release/gate-budget.json'), '--target-variable', '1800',
                                  '--ceiling-variable', '2700', '--out', '/nonexistent/x'],
                                 environ={}, client=release())
        self.assertEqual((status, stderr.getvalue()), (1, 'gate budget: the repository is not ' + REPO + '\n'))


class FakeGh(object):
    """The gh CLI: an issue list per label, and a record of every call. `fail` names a call that fails."""

    def __init__(self, issues=None, fail=None):
        self.issues = issues or {}
        self.calls = []
        self.fail = fail
        self.next = 40

    def __call__(self, argv, stdin):
        self.calls.append((list(argv), stdin))
        if self.fail and argv[:2] == self.fail:
            return 1, ''
        if argv[:2] == ['issue', 'list']:
            label = argv[argv.index('--label') + 1]
            return 0, json.dumps([{'number': n, 'title': t} for n, t in self.issues.get(label, [])])
        if argv[:2] == ['issue', 'create']:
            label = argv[argv.index('--label') + 1]
            self.issues.setdefault(label, []).append((self.next, argv[argv.index('--title') + 1]))
            self.next += 1
        return 0, ''


class TimingIssue(unittest.TestCase):
    def issue(self, gh, state, body='Single-pass gate time was 2040 s.\n', version=V):
        folder = Path(tempfile.mkdtemp())
        self.addCleanup(__import__('shutil').rmtree, str(folder))
        (folder / 'target.md').write_text(body)
        (folder / 'breach.md').write_text('breach ' + body)
        stdout, stderr = io.StringIO(), io.StringIO()
        with redirect_stdout(stdout), redirect_stderr(stderr):
            status = BUDGET.main(['issue', '--version', version, '--repo', REPO, '--state', state,
                                  '--issue-body', str(folder / 'breach.md'),
                                  '--target-issue-body', str(folder / 'target.md'),
                                  '--run-url', 'https://github.com/' + REPO + '/actions/runs/9'],
                                 environ={}, gh=gh)
        return status, stdout.getvalue(), stderr.getvalue()

    def test_r6201_retry_issue_is_idempotent(self):
        gh = FakeGh({'gate-time-over-target': [(3, 'Gate time over target: v0.58.0')]})
        # the estimate opens the version's issue; another version's issue with the same label is not it
        self.assertEqual(self.issue(gh, 'over_target'), (0, '', ''))
        creates = [c for c in gh.calls if c[0][:2] == ['issue', 'create']]
        self.assertEqual(len(creates), 1)
        argv, body = creates[0]
        self.assertEqual(argv, ['issue', 'create', '--repo', REPO, '--label', 'gate-time-over-target',
                                '--title', 'Gate time over target: v0.59.0', '--body-file', '-'])
        self.assertEqual(body, b'Single-pass gate time was 2040 s.\n\nRun: https://github.com/' + REPO.encode()
                         + b'/actions/runs/9\n')
        self.assertIn(['label', 'create', 'gate-time-over-target', '--repo', REPO, '--color', 'FBCA04',
                       '--description', 'A release gate took longer than its target', '--force'],
                      [c[0] for c in gh.calls])
        # a rerun, or the final report, updates that same issue
        gh.calls = []
        self.assertEqual(self.issue(gh, 'over_target', body='final\n'), (0, '', ''))
        self.assertEqual([c[0][:3] for c in gh.calls], [['issue', 'list', '--repo'], ['issue', 'edit', '40']])
        self.assertEqual(gh.calls[-1][0], ['issue', 'edit', '40', '--repo', REPO, '--body-file', '-'])
        self.assertTrue(gh.calls[-1][1].startswith(b'final\n'))
        self.assertEqual(gh.calls[0][0], ['issue', 'list', '--repo', REPO, '--label', 'gate-time-over-target',
                                          '--state', 'open', '--json', 'number,title', '--limit', '100'])
        # over the ceiling: the breach issue only, opened once and then updated
        gh.calls = []
        self.assertEqual(self.issue(gh, 'over_ceiling'), (0, '', ''))
        self.assertEqual(self.issue(gh, 'over_ceiling'), (0, '', ''))
        labels = [c[0][c[0].index('--label') + 1] for c in gh.calls if '--label' in c[0]]
        self.assertEqual(set(labels), {'gate-budget-breach'})
        self.assertEqual(gh.issues['gate-budget-breach'], [(41, 'E_GATE_BUDGET: v0.59.0 is over its gate ceiling')])
        self.assertEqual([c[0][:2] for c in gh.calls].count(['issue', 'edit']), 1)
        self.assertTrue([c for c in gh.calls if c[0][:2] == ['issue', 'edit']][0][1].startswith(b'breach '))
        # nothing closes an issue, and an on-target or incomplete report writes none
        self.assertNotIn('close', [c[0][1] for c in gh.calls])
        for state in ('on_target', 'incomplete'):
            gh.calls = []
            self.assertEqual(self.issue(gh, state), (0, '', ''))
            self.assertEqual(gh.calls, [])
        # a failed API call is a warning, exit 0: it never vetoes signing
        warning = ('::warning::The release timing issue could not be opened. Record the table before the next '
                   'preflight.\n')
        for fail in (['issue', 'list'], ['label', 'create'], ['issue', 'create']):
            with self.subTest(fail=fail):
                self.assertEqual(self.issue(FakeGh(fail=fail), 'over_target'), (0, warning, ''))
        self.assertEqual(self.issue(FakeGh({'gate-time-over-target': [(40, 'Gate time over target: v0.59.0')]},
                                           fail=['issue', 'edit']), 'over_target'), (0, warning, ''))

    def test_r6201_the_issue_step_runs_after_an_overrun_only(self):
        budget = workflow('release-candidate.yml')['jobs']['budget']
        issue = budget['steps'][-1]
        self.assertNotIn('continue-on-error', issue)
        self.assertIn('--run-url "$RUN_URL"', issue['run'])
        self.assertNotIn('gh issue', issue['run'])


if __name__ == '__main__':
    unittest.main()
