#!/usr/bin/env python3
"""The release gate's evidence and time, read from GitHub only.

Subcommands (each refusal is one `gate budget: <reason>` line on stderr and exit 1; invalid
arguments exit 2):
  gate-run  the newest gate.yml run that passed on S: a push of S to rel/<V>. Its id goes to
            GITHUB_OUTPUT as `gate_run_id`; the candidate's assembly reads its fast-gate artifacts.
  build-run the newest release-build.yml run that passed on a push of S to rel/<V> (a dispatched run
            is never release evidence). Its id and attempt go to GITHUB_OUTPUT as `build_run_id` and
            `build_run_attempt`, and for each of its six jobs the id and artifact-service digest of
            the artifact of the newest attempt that ran the job and passed it (`build_mac_id`,
            `build_mac_digest`, ..., `checker_windows_digest`). A job that a rerun copied counts in
            the attempt that ran it. No such attempt, no artifact of that name, two of them or an
            expired one refuses.
  check     the gate time of release V at release commit S (--commit, the commit the candidate's
            check job verified) against its budget. It reads every gate.yml, security.yml and
            release-build.yml run on rel/<V> and every release-candidate.yml run on candidate/v<V>; a
            run at another commit is left out and listed in excluded_runs. The run that --candidate-run-id names is read by its id,
            so a branch list that omits it changes nothing; it must be a release-candidate.yml run of
            candidate/v<V> at S.
            The verdict reads one pass: the newest passing gate.yml push attempt at S, the newest
            passing release-build.yml push attempt at S, and the candidate run being signed
            (--candidate-run-id and --candidate-attempt; without them, the newest successful candidate
            run at S). A candidate run that ran the builds itself (0.73.0 and before) is measured
            without a build run; another candidate run without one leaves the timing incomplete. A job
            that a rerun of the failed jobs copied counts once, as the job that ran it. The union of those jobs' run intervals (GitHub's own start and
            end times; a running job ends now) is total_seconds. Before signing (the estimate) the sign
            and install jobs are the allowances of the budget file; with --final it reads the candidate's
            sign job and its three `Native install (<target>)` jobs instead, and all three installs must
            have passed. Every run and attempt at S, security.yml included, is waste: retry_seconds,
            reported and never a verdict. Time a job waits for a runner is queue time, for information.
            The target (1,800 s) and the ceiling (2,700 s) are each one number in three places that must
            agree: release/gate-budget.json, a literal in tests/ci/test_gate_budget.py and a repository
            variable (RDY_GATE_TARGET_SECONDS, RDY_GATE_CEILING_SECONDS) that only the founder sets. It
            prints one table, writes gate-budget.json and exits 0 whatever the state: over the target it
            writes the target issue body, over the ceiling the breach issue body. Signing never waits on
            this verdict. A job that ran and ended before it started, or missing final evidence, leaves
            the timing incomplete: state and pass are null.
  issue     opens or updates the one open issue of an over-target or over-ceiling report of V, matched
            by its label and exact title. It never closes an issue. A failed write is a warning, exit 0.

It reads GitHub with the job's own token (GITHUB_TOKEN) through the read-only client in github.py, and
writes issues with the gh CLI (GH_TOKEN).
"""
import argparse
from datetime import datetime, timezone
import os
from pathlib import Path
import re
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import candidate as cand  # noqa: E402
import github as gh  # noqa: E402

ControllerError = cand.ControllerError
GATE_WORKFLOW = 'gate.yml'
BUILD_WORKFLOW = 'release-build.yml'
# Release evidence, of the gate and of the builds, comes from a push of S to rel/<V> only. A manual run
# (the hosted proof mode among them) or a run on another branch is not evidence.
GATE_EVENT = 'push'
CANDIDATE_WORKFLOW = 'release-candidate.yml'
SECURITY_WORKFLOW = 'security.yml'
WORKFLOWS = (GATE_WORKFLOW, SECURITY_WORKFLOW, BUILD_WORKFLOW, CANDIDATE_WORKFLOW)
TARGET_VARIABLE = 'RDY_GATE_TARGET_SECONDS'
CEILING_VARIABLE = 'RDY_GATE_CEILING_SECONDS'
CONTROL_TEST = 'tests/ci/test_gate_budget.py'
# The seven lines of release/gate-budget.json, in path order. The last two run after this check.
LINES = ('gate', 'candidate_check', 'candidate_build', 'manifest', 'budget', 'sign', 'install_check')
FOLLOWING = ('sign', 'install_check')
BUDGET_MAX = 86400
ATTEMPTS_MAX = 64
EXCLUDED_REASON = 'different release commit'
SECONDS_RE = re.compile(r'[1-9][0-9]{0,4}')
RUN_ID_RE = re.compile(r'[1-9][0-9]{0,18}')
ATTEMPT_RE = re.compile(r'[1-9][0-9]?')
TARGET_LITERAL_RE = re.compile(r'^RELEASE_GATE_TARGET_SECONDS = ([0-9]+)$', re.M)
CEILING_LITERAL_RE = re.compile(r'^RELEASE_GATE_CEILING_SECONDS = ([0-9]+)$', re.M)
STATES = ('on_target', 'over_target', 'over_ceiling')
ESTIMATE, FINAL = 'estimate', 'final'
# The jobs of each budget line: the gate line is every gate.yml job, and the candidate_build line every
# build and checker job of release-build.yml, or of a release-candidate.yml run that ran them itself.
# The lines are targets for the table; only the total is checked. The install checker jobs run beside
# the builds; their time shows under candidate_build.
CHECK_JOB = 'Candidate source and version'
BUDGET_JOB = 'Release gate budget'
SIGN_JOB = 'Sign SHA256SUMS'
CANDIDATE_LINES = {CHECK_JOB: 'candidate_check', 'Candidate manifest': 'manifest',
                   BUDGET_JOB: 'budget', SIGN_JOB: 'sign'}
CANDIDATE_BUILD_PREFIX = 'Native candidate ('
CHECKER_PREFIX = 'Install checker ('
INSTALL_PREFIX = 'Native install ('
INSTALL_JOBS = tuple(INSTALL_PREFIX + target + ')' for target in cand.RELEASE_TARGETS)
# The six jobs of release-build.yml whose artifacts the candidate run takes: (output prefix, job name,
# kind, target).
BUILD_JOBS = tuple((kind + '_' + short, prefix + target + ')', kind, target)
                   for kind, prefix in (('build', CANDIDATE_BUILD_PREFIX), ('checker', CHECKER_PREFIX))
                   for short, target in (('mac', cand.RELEASE_TARGETS[0]), ('linux', cand.LINUX_TARGET),
                                         ('windows', cand.WINDOWS_TARGET)))
# Read only by the final report: before signing these are the allowances of the budget file.
AFTER_SIGNING = (SIGN_JOB,) + INSTALL_JOBS
UTC_FORMAT = '%Y-%m-%dT%H:%M:%SZ'
# How one job's GitHub times read: a job that ran, a copy that a rerun of the failed jobs made, a job no
# runner took, and a job that ran and ended before it started.
RAN, COPIED, QUEUED, INVALID = 'ran', 'copied', 'queued', 'invalid'
# The issues: label, exact title, label colour and description, and the last sentence of the body.
ISSUES = {
    'over_target': ('gate-time-over-target', 'Gate time over target: v{version}', 'FBCA04',
                    'A release gate took longer than its target', 'Put the repair first in the next plan.'),
    'over_ceiling': ('gate-budget-breach', 'E_GATE_BUDGET: v{version} is over its gate ceiling', 'B60205',
                     'A release went over its gate ceiling',
                     'Only a gate-repair plan may start until this issue closes.'),
}
ISSUE_LIST_LIMIT = 100
ISSUE_WARNING = '::warning::The release timing issue could not be opened. Record the table before the next preflight.'


def gate_branch(version):
    if not (isinstance(version, str) and cand.VERSION_RE.fullmatch(version)):
        raise ControllerError('the version is not 0.<minor>.0')
    return 'rel/' + version


def full_commit(commit):
    """`commit`, when it is a full 40-hex SHA."""
    if not (isinstance(commit, str) and cand.COMMIT_RE.fullmatch(commit)):
        raise ControllerError('the commit is not a full 40-hex SHA')
    return commit


def newest_passed(runs, commit, branch, event=None):
    """The newest listed run (by run id) that passed at `commit` on `branch`, of `event` when one is named, or
    None. A listed run is its latest attempt, so the run passed when that attempt did."""
    passed = [run for run in runs
              if (run.head_sha, run.head_branch, run.status, run.conclusion) == (commit, branch, 'completed', 'success')
              and (event is None or run.event == event)]
    return max(passed, key=lambda run: run.run_id) if passed else None


def gate_run(client, version, commit):
    """The id of the newest gate.yml run that passed on `commit`, pushed to rel/<version>."""
    branch = gate_branch(version)
    full_commit(commit)
    runs = client.workflow_runs(GATE_WORKFLOW, branch=branch, event=GATE_EVENT, head_sha=commit, status='success')
    run = newest_passed(runs, commit, branch, GATE_EVENT)
    if run is None:
        raise ControllerError('no gate run passed at ' + commit)
    return run.run_id


def build_artifact_name(kind, target, attempt):
    """The Actions artifact name of one build or checker job of release-build.yml in one attempt."""
    if kind == 'build':
        return cand.artifact_name(target, attempt)
    return 'rdy-checker-' + target + '-a' + str(attempt)


def build_run(client, version, commit, now):
    """(run id, attempt, artifacts) of the newest release-build.yml run that passed on `commit`, pushed to
    rel/<version>. artifacts: (output prefix, artifact fact) for each of BUILD_JOBS, from the newest attempt
    that ran the job and passed it; a job that a rerun copied ran in an earlier attempt."""
    branch = gate_branch(version)
    full_commit(commit)
    runs = client.workflow_runs(BUILD_WORKFLOW, branch=branch, event=GATE_EVENT, head_sha=commit,
                                status='success')
    run = newest_passed(runs, commit, branch, GATE_EVENT)
    if run is None:
        raise ControllerError('no build run passed at ' + commit)
    if run.run_attempt > ATTEMPTS_MAX:
        raise ControllerError('run ' + str(run.run_id) + ' has more than ' + str(ATTEMPTS_MAX) + ' attempts')
    where = 'build run ' + str(run.run_id)
    passed = {}
    for attempt in range(run.run_attempt, 0, -1):
        for job in client.attempt_job_times(run.run_id, attempt):
            if job.conclusion == 'success' and job_intervals(job, now)[0] in (RAN, INVALID):
                passed.setdefault(job.name, attempt)
    artifacts = client.run_artifacts(run.run_id)
    chosen = []
    for key, job_name, kind, target in BUILD_JOBS:
        if job_name not in passed:
            raise ControllerError('no attempt of ' + where + ' ran and passed ' + job_name)
        name = build_artifact_name(kind, target, passed[job_name])
        found = [artifact for artifact in artifacts if artifact.name == name]
        if not found:
            raise ControllerError(where + ' has no artifact ' + name)
        if len(found) > 1:
            raise ControllerError(where + ' has more than one artifact ' + name)
        if found[0].expired:
            raise ControllerError('the artifact ' + name + ' of ' + where + ' has expired')
        chosen.append((key, found[0]))
    return run.run_id, run.run_attempt, chosen


def read_budget(raw):
    """The budget file: schema 1, the target, the ceiling, and the seven lines that add up to the target."""
    value = cand.loads(raw)
    cand.closed(value, ('schema', 'target_seconds', 'ceiling_seconds', 'lines'), 'the budget file')
    if value['schema'] != 1 or type(value['schema']) is not int:
        raise ControllerError('the budget file is not schema 1')
    target, ceiling = value['target_seconds'], value['ceiling_seconds']
    for seconds, what in ((target, 'target'), (ceiling, 'ceiling')):
        if not cand.is_int(seconds, 1) or seconds > BUDGET_MAX:
            raise ControllerError('the ' + what + ' is not a number of seconds')
    if ceiling < target:
        raise ControllerError('the ceiling is under the target')
    lines = value['lines']
    if not (isinstance(lines, dict) and list(lines) == list(LINES)):
        raise ControllerError('the budget lines are not exactly ' + ', '.join(LINES))
    if not all(cand.is_int(lines[name], 1) for name in LINES):
        raise ControllerError('a budget line is not a number of seconds')
    if sum(lines.values()) != target:
        raise ControllerError('the budget lines add up to ' + str(sum(lines.values())) + ' s, not the target '
                              + str(target) + ' s')
    return value


def control_literals(text):
    """(target, ceiling): the two literals of the control test."""
    found = []
    for pattern, name in ((TARGET_LITERAL_RE, 'RELEASE_GATE_TARGET_SECONDS'),
                          (CEILING_LITERAL_RE, 'RELEASE_GATE_CEILING_SECONDS')):
        values = pattern.findall(text)
        if len(values) != 1:
            raise ControllerError('the control test does not hold one ' + name + ' literal')
        found.append(int(values[0]))
    return tuple(found)


def agreed_lines(budget, literals, target_variable, ceiling_variable):
    """(target, ceiling), when the file, the control test and the repository variables agree."""
    agreed = []
    for key, literal, variable, name in (('target_seconds', literals[0], target_variable, TARGET_VARIABLE),
                                         ('ceiling_seconds', literals[1], ceiling_variable, CEILING_VARIABLE)):
        if not (isinstance(variable, str) and variable):
            raise ControllerError('the repository variable ' + name + ' is not set')
        if not SECONDS_RE.fullmatch(variable):
            raise ControllerError('the repository variable ' + name + ' is not a number of seconds')
        seconds = budget[key]
        if not (seconds == literal == int(variable)):
            raise ControllerError('the ' + key.split('_')[0] + ' differs: release/gate-budget.json ' + str(seconds)
                                  + ' s, ' + CONTROL_TEST + ' ' + str(literal) + ' s, ' + name + ' ' + variable + ' s')
        agreed.append(seconds)
    return tuple(agreed)


def utc_seconds(text):
    return int(datetime.strptime(text, UTC_FORMAT).replace(tzinfo=timezone.utc).timestamp())


def utc_text(seconds):
    return datetime.fromtimestamp(seconds, timezone.utc).strftime(UTC_FORMAT)


def job_intervals(job, now):
    """(kind, run interval or None, queue interval) of one job.

    A job counts from the second a runner started it to the second it completed, or to now while it
    runs (RAN). Before that it waits in the queue; a creation time after the start is clock skew and
    waits nothing. A job that no runner took (skipped, or cancelled in the queue) has no run interval
    and only queue time (QUEUED), whatever order GitHub gives its times. A rerun of the failed jobs
    copies each passed job into the new attempt with a new creation time and its old start and end
    (COPIED): its interval is the one that the earlier attempt ran. A job that ran and ended before
    it started (INVALID) has no interval: the measurement is incomplete. A missing end of a completed
    job that ran is a controller error."""
    queued = utc_seconds(job.created_at)
    if job.runner_id is None or job.started_at is None or job.status not in ('in_progress', 'completed'):
        end = utc_seconds(job.completed_at) if job.completed_at is not None else now
        return QUEUED, None, (queued, max(queued, end))
    start = utc_seconds(job.started_at)
    if job.status == 'completed':
        if job.completed_at is None:
            raise ControllerError('job ' + str(job.job_id) + ' completed with no end time')
        end = utc_seconds(job.completed_at)
    else:
        end = max(now, start)
    if job.status == 'completed' and job.run_attempt > 1 and start <= end <= queued:
        return COPIED, (start, end), (queued, queued)
    if end < start:
        return INVALID, None, (queued, max(queued, start))
    return RAN, (start, end), (queued, max(queued, start))


def attempt_result(jobs):
    """One word for an attempt, from its jobs: running while a job has not completed."""
    if any(job.status != 'completed' for job in jobs):
        return 'running'
    if all(job.conclusion in ('success', 'skipped') for job in jobs):
        return 'success'
    return 'failure'


def line_of(workflow, job_name):
    """The budget line a job's time shows under in the table, or None (the security run has no line)."""
    if workflow == GATE_WORKFLOW:
        return 'gate'
    if workflow in (BUILD_WORKFLOW, CANDIDATE_WORKFLOW) and job_name.startswith((CANDIDATE_BUILD_PREFIX,
                                                                                 CHECKER_PREFIX)):
        return 'candidate_build'
    if workflow == CANDIDATE_WORKFLOW:
        if job_name.startswith(INSTALL_PREFIX):
            return 'install_check'
        return CANDIDATE_LINES.get(job_name)
    return None


def named_run(client, version, commit, run_id):
    """The candidate run being signed, read by its id: GitHub's list of a branch can omit it. It is accepted
    only as a release-candidate.yml run of candidate/v<version> at `commit`."""
    not_ours = 'candidate run ' + str(run_id) + ' is not a ' + CANDIDATE_WORKFLOW + ' run of v' + version
    try:
        run = client.workflow_run(run_id)
    except gh.Absent:
        raise ControllerError(not_ours)
    if (run.path, run.head_branch) != ('.github/workflows/' + CANDIDATE_WORKFLOW, 'candidate/v' + version):
        raise ControllerError(not_ours)
    if run.head_sha != commit:
        raise ControllerError('candidate run ' + str(run_id) + ' is not at the release commit')
    return run


def release_attempts(client, version, commit, now, named=None):
    """Every attempt of every run of `version` at release commit `commit`: (rows, excluded, listed, timed).
    rows: one per attempt, with the run and queue intervals of its jobs (a copied job adds none: its time
    is the earlier attempt's). excluded: the runs at another commit, which do not count (by run id).
    listed: workflow -> every listed run of its branch; `named`, the candidate run `named_run` read,
    takes the place of its row or joins the list that omits it. timed: (workflow, run id) -> attempt ->
    its jobs as (job, kind, run interval, queue interval)."""
    branch = gate_branch(version)
    full_commit(commit)
    rows, excluded, listed, timed = [], [], {}, {}
    for workflow, ref in ((GATE_WORKFLOW, branch), (SECURITY_WORKFLOW, branch), (BUILD_WORKFLOW, branch),
                          (CANDIDATE_WORKFLOW, 'candidate/v' + version)):
        listed[workflow] = []
        found = client.workflow_runs(workflow, branch=ref)
        if workflow == CANDIDATE_WORKFLOW and named is not None:
            found = [run for run in found if run.run_id != named.run_id] + [named]
        for run in found:
            if run.head_branch != ref:
                raise ControllerError('GitHub listed a ' + workflow + ' run of another branch')
            if run.run_attempt > ATTEMPTS_MAX:
                raise ControllerError('run ' + str(run.run_id) + ' has more than ' + str(ATTEMPTS_MAX) + ' attempts')
            listed[workflow].append(run)
            if run.head_sha != commit:
                excluded.append({'run_id': run.run_id, 'head_sha': run.head_sha, 'reason': EXCLUDED_REASON})
                continue
            attempts = timed.setdefault((workflow, run.run_id), {})
            for attempt in range(1, run.run_attempt + 1):
                jobs = client.attempt_job_times(run.run_id, attempt)
                entries = [(job,) + job_intervals(job, now) for job in jobs]
                attempts[attempt] = entries
                ran = [interval for _, kind, interval, _ in entries if kind == RAN]
                lines = [(line_of(workflow, job.name), interval) for job, kind, interval, _ in entries
                         if kind == RAN and line_of(workflow, job.name) is not None]
                rows.append({'workflow': workflow, 'run_id': run.run_id, 'attempt': attempt, 'jobs': len(jobs),
                             'ran': ran, 'waited': [queue for _, _, _, queue in entries], 'lines': lines,
                             'invalid': [job.job_id for job, kind, _, _ in entries if kind == INVALID],
                             'result': attempt_result(jobs), 'url': run.html_url})
    rows.sort(key=lambda row: (min([s for s, _ in row['ran'] + row['waited']] or [0]), row['run_id'],
                               row['attempt']))
    return rows, sorted(excluded, key=lambda run: run['run_id']), listed, timed


def union_seconds(intervals):
    """The length of the union of [start, end] intervals: time two runs share counts once."""
    total, last_end = 0, None
    for start, end in sorted(intervals):
        if last_end is None or start > last_end:
            total += end - start
            last_end = end
        elif end > last_end:
            total += end - last_end
            last_end = end
    return total


def executed(attempts, attempt, entry):
    """(how, attempt, job, interval): where one job of `attempt` ran. A copy resolves to the latest earlier
    attempt that ran a job of its name. `how` is RAN, QUEUED (no runner took it), INVALID (its time, or its
    original's, is out of order) or None (a copy with no earlier run)."""
    job, kind, interval, _ = entry
    if kind != COPIED:
        return kind, attempt, job, interval
    for earlier in range(attempt - 1, 0, -1):
        for other, other_kind, other_interval, _ in attempts.get(earlier, ()):
            if other.name == job.name and other_kind != COPIED:
                return other_kind, earlier, other, other_interval
    return None, attempt, job, None


def candidate_selection(listed, version, commit, candidate):
    """The candidate run and attempt whose time is measured: the one named (being signed), or the newest
    successful candidate run at S, or None. `listed` holds the named run as `named_run` accepted it."""
    if candidate is None:
        run = newest_passed(listed[CANDIDATE_WORKFLOW], commit, 'candidate/v' + version)
        return None if run is None else (run.run_id, run.run_attempt)
    run_id, attempt = candidate
    run = next(run for run in listed[CANDIDATE_WORKFLOW] if run.run_id == run_id)
    if attempt > run.run_attempt:
        raise ControllerError('candidate run ' + str(run_id) + ' has no attempt ' + str(attempt))
    return run_id, attempt


def select(listed, timed, version, commit, candidate, final):
    """(selected, missing, gate, candidate, build): the jobs of one pass and the evidence that is not there.

    The gate pass is every job of the newest passing gate.yml push attempt at S. The candidate is the
    attempt `candidate_selection` names: each of its successful jobs and its budget job, each copied job
    resolved to the attempt that ran it. Before signing (the estimate) its sign and install jobs are not
    read; a final report reads them and needs the sign job and the three install jobs to have passed.
    The builds are every job of the newest passing release-build.yml push attempt at S, unless the
    candidate attempt holds build jobs of its own (0.73.0 and before). A candidate attempt with its check
    job and no build job needs that run.
    A selected job appears once: (workflow, run id, attempt, job id, name, interval)."""
    selected, missing = {}, []

    def take(workflow, run_id, attempts, attempt, entry):
        how, ran_in, job, interval = executed(attempts, attempt, entry)
        if how is None:
            missing.append({'workflow': workflow, 'job': entry[0].name, 'reason': 'a copied job has no earlier run'})
        elif how == RAN:
            selected[(workflow, run_id, ran_in, job.job_id)] = (job.name, interval)
        return how

    def take_passed(workflow):
        """Takes every job of the newest passing push attempt at S of `workflow`: (run id, attempt) or None."""
        run = newest_passed(listed[workflow], commit, gate_branch(version), GATE_EVENT)
        if run is None:
            return None
        attempts = timed[(workflow, run.run_id)]
        for entry in attempts[run.run_attempt]:
            take(workflow, run.run_id, attempts, run.run_attempt, entry)
        return run.run_id, run.run_attempt

    gate = take_passed(GATE_WORKFLOW)
    if gate is None:
        missing.append({'workflow': GATE_WORKFLOW, 'job': None, 'reason': 'no gate run passed at the release commit'})
    chosen = candidate_selection(listed, version, commit, candidate)
    names = set()
    if chosen is not None:
        run_id, attempt = chosen
        attempts = timed[(CANDIDATE_WORKFLOW, run_id)]
        named = {}
        for entry in attempts[attempt]:
            job = entry[0]
            names.add(job.name)
            if job.name in AFTER_SIGNING:
                named.setdefault(job.name, entry)
                if not final:
                    continue
            if job.conclusion == 'success' or job.name == BUDGET_JOB:
                take(CANDIDATE_WORKFLOW, run_id, attempts, attempt, entry)
        if final:
            for name in AFTER_SIGNING:
                entry = named.get(name)
                if entry is None:
                    missing.append({'workflow': CANDIDATE_WORKFLOW, 'job': name, 'reason': 'missing'})
                elif entry[0].conclusion != 'success':
                    missing.append({'workflow': CANDIDATE_WORKFLOW, 'job': name, 'reason': 'did not pass'})
    build = None
    if not any(name.startswith((CANDIDATE_BUILD_PREFIX, CHECKER_PREFIX)) for name in names):
        build = take_passed(BUILD_WORKFLOW)
        if build is None and CHECK_JOB in names:
            missing.append({'workflow': BUILD_WORKFLOW, 'job': None,
                            'reason': 'no build run passed at the release commit'})
    order = {workflow: n for n, workflow in enumerate(WORKFLOWS)}
    rows = [{'workflow': key[0], 'run_id': key[1], 'attempt': key[2], 'job_id': key[3], 'name': name,
             'interval': interval} for key, (name, interval) in selected.items()]
    rows.sort(key=lambda row: (order[row['workflow']], row['interval'][0], row['run_id'], row['attempt'],
                               row['job_id']))
    return rows, missing, gate, chosen, build


def check(client, version, commit, budget, literals, target_variable, ceiling_variable, now, candidate=None,
          final=False):
    """The gate time of the release at release commit `commit` against the target and the ceiling: the record.

    `candidate` is the (run id, attempt) being signed, or None for the newest successful candidate run at S;
    `final` reads its sign and install jobs instead of their allowances, and needs `candidate`. With the
    timing complete, `pass` is true in every state and `state` says which line the total is under; with
    invalid or missing evidence both are None. Waste (every attempt at S) never changes the state."""
    gate_branch(version)
    full_commit(commit)
    if final and candidate is None:
        raise ControllerError('pass candidate-run-id and candidate-attempt with --final')
    target, ceiling = agreed_lines(budget, literals, target_variable, ceiling_variable)
    named = None if candidate is None else named_run(client, version, commit, candidate[0])
    rows, excluded, listed, timed = release_attempts(client, version, commit, now, named)
    selected, missing, gate, chosen, build = select(listed, timed, version, commit, candidate, final)
    invalid = sorted({job_id for row in rows for job_id in row['invalid']})
    complete = not missing and not invalid
    spent = union_seconds([interval for row in rows for interval in row['ran']])
    queued = union_seconds([interval for row in rows for interval in row['waited']])
    following = 0 if final else sum(budget['lines'][name] for name in FOLLOWING)
    single = union_seconds([row['interval'] for row in selected])
    total = single + following
    runs = []
    for row in rows:
        times = row['ran'] or row['waited']
        runs.append({'workflow': row['workflow'], 'run_id': row['run_id'], 'attempt': row['attempt'],
                     'jobs': row['jobs'],
                     'started_at': utc_text(min(s for s, _ in times)) if times else None,
                     'ended_at': utc_text(max(e for _, e in times)) if times else None,
                     'seconds': union_seconds(row['ran']), 'queue_seconds': union_seconds(row['waited']),
                     'result': row['result'], 'url': row['url']})
    lines = []
    for name in LINES:
        waste = [interval for row in rows for line, interval in row['lines'] if line == name]
        picked = [row['interval'] for row in selected if line_of(row['workflow'], row['name']) == name]
        after = name in FOLLOWING and not final
        lines.append({'line': name, 'target_seconds': budget['lines'][name],
                      'seconds': None if after else union_seconds(waste),
                      'selected_seconds': None if after else union_seconds(picked)})
    if not complete:
        state = None
    else:
        state = 'on_target' if total <= target else 'over_target' if total <= ceiling else 'over_ceiling'
    return {
        'schema': 1, 'version': version, 'commit': commit, 'measurement': FINAL if final else ESTIMATE,
        'target_seconds': target, 'ceiling_seconds': ceiling, 'limit_seconds': ceiling, 'gate_seconds': spent,
        'retry_seconds': spent, 'queue_seconds': queued, 'following_seconds': following, 'total_seconds': total,
        'timing_complete': complete, 'state': state, 'pass': True if complete else None,
        'invalid_time_jobs': invalid, 'missing_evidence': missing,
        'gate_run': None if gate is None else {'run_id': gate[0], 'attempt': gate[1]},
        'candidate_run': None if chosen is None else {'run_id': chosen[0], 'attempt': chosen[1]},
        'build_run': None if build is None else {'run_id': build[0], 'attempt': build[1]},
        'selected_jobs': [{'workflow': row['workflow'], 'run_id': row['run_id'], 'attempt': row['attempt'],
                           'job_id': row['job_id'], 'name': row['name'],
                           'started_at': utc_text(row['interval'][0]), 'ended_at': utc_text(row['interval'][1]),
                           'seconds': row['interval'][1] - row['interval'][0]} for row in selected],
        'checked_at': utc_text(now), 'lines': lines, 'runs': runs, 'excluded_runs': excluded,
    }


def table(record):
    """The run summary: one row per attempt, the single-pass lines against their targets, the waste row,
    then the sums."""
    lines = ['## Release gate time: v' + record['version'], '',
             '| Workflow | Run | Attempt | Jobs | Started | Ended | Job seconds | Queue seconds | Result |',
             '|---|---|---|---|---|---|---|---|---|']
    for run in record['runs']:
        lines.append('| ' + ' | '.join([run['workflow'], '[' + str(run['run_id']) + '](' + run['url'] + ')',
                                        str(run['attempt']), str(run['jobs']), run['started_at'] or '-',
                                        run['ended_at'] or '-', str(run['seconds']), str(run['queue_seconds']),
                                        run['result']]) + ' |')
    lines += ['', '| Line | Target seconds | Seconds |', '|---|---|---|']
    for line in record['lines']:
        seconds = line['selected_seconds']
        mark = '' if seconds is None or seconds <= line['target_seconds'] else ' (over)'
        lines.append('| ' + line['line'] + ' | ' + str(line['target_seconds']) + ' | '
                     + ('after this check' if seconds is None else str(seconds) + mark) + ' |')
    lines.append('| waste | - | ' + str(record['retry_seconds']) + ' |')

    def run_text(selection):
        return 'none' if selection is None else 'run ' + str(selection['run_id']) + ' attempt ' + str(
            selection['attempt'])
    final = record['measurement'] == FINAL
    lines += ['', 'Release commit: ' + record['commit'] + '.',
              'Measurement: ' + record['measurement'] + '.',
              'Runs at another commit (not counted): ' + str(len(record['excluded_runs'])) + '.',
              'Selected gate pass: ' + run_text(record['gate_run']) + '; candidate: '
              + run_text(record['candidate_run'])
              + ('' if record['build_run'] is None else '; builds: ' + run_text(record['build_run'])) + '.',
              'Gate time (the union of the job times above): ' + str(record['gate_seconds']) + ' s.',
              'Waste (every run and attempt on this commit; never a verdict): ' + str(record['retry_seconds']) + ' s.',
              'Queue time (jobs that waited for a runner; not counted): ' + str(record['queue_seconds']) + ' s.',
              'Signing and the install check: ' + ('measured in the lines above.' if final else
                                                   str(record['following_seconds']) + ' s (allowance).'),
              'Total: ' + str(record['total_seconds']) + ' s. Target ' + str(record['target_seconds'])
              + ' s; ceiling ' + str(record['limit_seconds']) + ' s.']
    if not record['timing_complete']:
        lines.append('Timing incomplete: no state. Invalid time: '
                     + (', '.join(str(j) for j in record['invalid_time_jobs']) or 'none') + '. Missing: '
                     + (', '.join(m['workflow'] + (' ' + m['job'] if m['job'] else '') + ' (' + m['reason'] + ')'
                                  for m in record['missing_evidence']) or 'none') + '.')
    return '\n'.join(lines) + '\n'


def issue_lead(record):
    """The first sentences of the issue body of an over-target or over-ceiling record."""
    return ['Single-pass gate time was ' + str(record['total_seconds']) + ' s. The target is '
            + str(record['target_seconds']) + ' s and the ceiling is ' + str(record['ceiling_seconds'])
            + ' s. Signing continues.',
            'Waste: every run and attempt on this commit took ' + str(record['retry_seconds'])
            + ' s. Waste never stops a release.',
            ISSUES[record['state']][4]]


def client_from(environ):
    return gh.GitHub(gh.UrllibTransport(environ.get('GITHUB_TOKEN', '')))


def run_id_argument(text):
    if not RUN_ID_RE.fullmatch(text):
        raise argparse.ArgumentTypeError('not a positive integer')
    return int(text)


def attempt_argument(text):
    if not (ATTEMPT_RE.fullmatch(text) and int(text) <= ATTEMPTS_MAX):
        raise argparse.ArgumentTypeError('not an attempt from 1 to ' + str(ATTEMPTS_MAX))
    return int(text)


def main(argv=None, environ=None, client=None, now=None, gh=None):
    environ = os.environ if environ is None else environ
    parser = argparse.ArgumentParser(prog='gate_budget.py', description='The release gate evidence and time.')
    sub = parser.add_subparsers(dest='command')
    sub.required = True
    for name in ('gate-run', 'build-run'):
        p = sub.add_parser(name)
        p.add_argument('--version', required=True)
        p.add_argument('--commit', required=True)
        p.add_argument('--github-output', type=Path)
    p = sub.add_parser('check')
    p.add_argument('--version', required=True)
    p.add_argument('--repo', required=True)
    p.add_argument('--commit', required=True)
    p.add_argument('--budget-file', type=Path, required=True)
    p.add_argument('--control-test', type=Path)
    p.add_argument('--target-variable', required=True)
    p.add_argument('--ceiling-variable', required=True)
    p.add_argument('--candidate-run-id', type=run_id_argument)
    p.add_argument('--candidate-attempt', type=attempt_argument)
    p.add_argument('--final', action='store_true')
    p.add_argument('--out', type=Path, required=True)
    p.add_argument('--summary', type=Path)
    p.add_argument('--issue-body', type=Path)
    p.add_argument('--target-issue-body', type=Path)
    p.add_argument('--github-output', type=Path)
    p = sub.add_parser('issue')
    p.add_argument('--version', required=True)
    p.add_argument('--repo', required=True)
    p.add_argument('--state', required=True, choices=STATES + ('incomplete',))
    p.add_argument('--issue-body', type=Path, required=True)
    p.add_argument('--target-issue-body', type=Path, required=True)
    p.add_argument('--run-url', required=True)
    args = parser.parse_args(argv)
    if args.command in ('gate-run', 'build-run'):
        try:
            client = client or client_from(environ)
            if args.command == 'gate-run':
                run_id = gate_run(client, args.version, args.commit)
                lines = ['gate_run_id=' + str(run_id)]
                said = 'gate run ' + str(run_id) + ' passed at ' + args.commit
            else:
                moment = int(datetime.now(timezone.utc).timestamp()) if now is None else now
                run_id, attempt, chosen = build_run(client, args.version, args.commit, moment)
                lines = ['build_run_id=' + str(run_id), 'build_run_attempt=' + str(attempt)]
                for key, artifact in chosen:
                    lines += [key + '_id=' + str(artifact.artifact_id), key + '_digest=' + artifact.digest]
                said = 'build run ' + str(run_id) + ' passed at ' + args.commit
            if args.github_output:
                with open(str(args.github_output), 'a') as output:
                    output.write(''.join(line + '\n' for line in lines))
            sys.stdout.write(said + '\n')
        except ControllerError as error:
            sys.stderr.write('gate budget: ' + str(error) + '\n')
            return 1
        except OSError:
            sys.stderr.write('gate budget: a file operation failed\n')
            return 1
        return 0
    if args.command == 'issue':
        return main_issue(args, environ, gh)
    return main_check(args, environ, client, now)


def write_text(path, text):
    if path is not None:
        with open(str(path), 'a', encoding='utf-8') as handle:
            handle.write(text)


def main_check(args, environ, client, now):
    """`check`: exit 0 with a record in every state, 1 on a refusal (a controller error). Over the target it
    writes the target issue body, over the ceiling the breach issue body; neither stops signing."""
    try:
        try:
            if args.repo != gh.REPOSITORY:
                raise ControllerError('the repository is not ' + gh.REPOSITORY)
            if (args.candidate_run_id is None) != (args.candidate_attempt is None):
                raise ControllerError('pass candidate-run-id and candidate-attempt together')
            if args.final and args.candidate_run_id is None:
                raise ControllerError('pass candidate-run-id and candidate-attempt with --final')
            gate_branch(args.version)
            full_commit(args.commit)
            budget = read_budget(args.budget_file.read_bytes()[:cand.RECORD_MAX + 1])
            control = args.control_test or args.budget_file.resolve().parent.parent / CONTROL_TEST
            literals = control_literals(Path(control).read_text(encoding='utf-8'))
            client = client or client_from(environ)
            moment = int(datetime.now(timezone.utc).timestamp()) if now is None else now
            candidate = None if args.candidate_run_id is None else (args.candidate_run_id, args.candidate_attempt)
            record = check(client, args.version, args.commit, budget, literals, args.target_variable,
                           args.ceiling_variable, moment, candidate=candidate, final=args.final)
        except OSError:
            raise ControllerError('a file operation failed')
        text = table(record)
        sys.stdout.write(text)
        write_text(args.summary, text)
        args.out.parent.mkdir(parents=True, exist_ok=True)
        cand.write_new(args.out, cand.canonical(record))
        write_text(args.github_output, 'state=' + (record['state'] or 'incomplete') + '\n')
        if record['state'] in ISSUES:
            lead = issue_lead(record)
            write_text(args.summary, '\n**' + lead[0] + '**\n')
            body = args.target_issue_body if record['state'] == 'over_target' else args.issue_body
            write_text(body, '\n'.join(lead) + '\n\n' + text)
        return 0
    except ControllerError as error:
        sys.stderr.write('gate budget: ' + str(error) + '\n')
        return 1


def gh_cli(environ):
    """Runs `gh <argv>` with `stdin`: (exit status, stdout text). A gh that cannot start or hangs fails."""
    env = dict(environ)

    def run(argv, stdin):
        try:
            status, out, _ = cand.run_bounded(['gh'] + list(argv), stdin=stdin, env=env)
        except ControllerError:
            return 1, ''
        return status, out.decode('utf-8', 'replace')
    return run


def write_issue(run, repo, version, state, body):
    """Opens or updates the one open issue of `state` for `version`, matched by its label and exact title.
    True when GitHub took the write."""
    label, title, color, about, _ = ISSUES[state]
    title = title.format(version=version)
    status, out = run(['issue', 'list', '--repo', repo, '--label', label, '--state', 'open', '--json', 'number,title',
                       '--limit', str(ISSUE_LIST_LIMIT)], None)
    if status != 0:
        return False
    try:
        rows = cand.loads(out.encode('utf-8'), limit=cand.RECORD_MAX)
    except ControllerError:
        return False
    if not isinstance(rows, list):
        return False
    numbers = sorted(row['number'] for row in rows
                     if isinstance(row, dict) and row.get('title') == title and cand.is_int(row.get('number'), 1))
    if numbers:
        status, _ = run(['issue', 'edit', str(numbers[0]), '--repo', repo, '--body-file', '-'], body)
        return status == 0
    status, _ = run(['label', 'create', label, '--repo', repo, '--color', color, '--description', about, '--force'],
                    None)
    if status != 0:
        return False
    status, _ = run(['issue', 'create', '--repo', repo, '--label', label, '--title', title, '--body-file', '-'], body)
    return status == 0


def main_issue(args, environ, run):
    """`issue`: exit 0 always once the arguments parse. Only an over-target or over-ceiling state writes."""
    if args.state not in ISSUES:
        return 0
    written = False
    try:
        gate_branch(args.version)
        path = args.target_issue_body if args.state == 'over_target' else args.issue_body
        with open(str(path), 'rb') as handle:
            text = handle.read(cand.RECORD_MAX + 1)
        if len(text) <= cand.RECORD_MAX:
            body = text + ('\nRun: ' + args.run_url + '\n').encode('utf-8')
            written = write_issue(run or gh_cli(environ), args.repo, args.version, args.state, body)
    except (ControllerError, OSError):
        written = False
    if not written:
        sys.stdout.write(ISSUE_WARNING + '\n')
    return 0


if __name__ == '__main__':
    sys.exit(main())
