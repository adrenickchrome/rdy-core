"""The read-only release advancer: stages, trusted-parser qualification, App binding, attestation holds, the
failed-read exit and the workflow's read-only policy.

Nothing here reaches the network or needs a `.git`. `decide` runs on fake facts; the readers take file text as a
string; the REST client runs on a fake transport. The trusted `eligibility.py` text is the fixture of the
`56f1c27d` SECURITY_WORKFLOWS block, and the workflow files are read from the working tree.
"""
import copy
import importlib.util
import io
import json
from pathlib import Path
import re
import sys
import unittest
from unittest import mock
import zipfile

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / '.github/workflows'
FIXTURE = Path(__file__).resolve().parent / 'fixtures' / 'eligibility-56f1c27d-security.txt'
SCRIPT = ROOT / 'scripts/ci/release_advance.py'

spec = importlib.util.spec_from_file_location('release_advance', SCRIPT)
ra = importlib.util.module_from_spec(spec)
sys.modules['release_advance'] = ra
spec.loader.exec_module(ra)

PIN = '56f1c27d0c59de9273c338558b4bf642d6a5bc15'
S = 'a' * 40
MAIN = 'b' * 40
GATE_JOB = 'Release gate (x86_64-unknown-linux-gnu)'
GATE_PATH = '.github/workflows/gate.yml'
FAST = 'Fast gate (Linux x86-64)'   # the job the previous signer required and main no longer defines
APP_HOLD = 'no enrolled release-controller App'


def text_of(name):
    return (WORKFLOWS / name).read_text()


def code_of(text):
    return re.sub(r'(?m)^\s*#.*$', '', text)


def trust(jobs=None):
    """The trusted facts at the fixture pin, with every required job defined unless `jobs` says otherwise."""
    required, events = ra.read_security_policy(FIXTURE.read_text())
    if jobs is None:
        jobs = {}
        for name, path in required.items():
            jobs.setdefault(path, []).append(name)
    return {'pin': PIN, 'required': required, 'events': events, 'jobs': jobs}


def no_security_run():
    return {'run_id': None, 'conclusion': None, 'newer_in_progress': False, 'jobs': {}}


def security_run(trust_facts, path, run_id=7, conclusion='success', job_conclusion='success',
                 newer_in_progress=False):
    """The newest completed allowed-event run of one workflow at S, with each required job of it once."""
    jobs = {name: [{'status': 'completed', 'conclusion': job_conclusion}]
            for name, where in trust_facts['required'].items() if where == path}
    return {'run_id': run_id, 'conclusion': conclusion, 'newer_in_progress': newer_in_progress, 'jobs': jobs}


def empty_security(trust_facts):
    return {path: no_security_run() for path in set(trust_facts['required'].values())}


def passing_security(trust_facts):
    return {path: security_run(trust_facts, path) for path in set(trust_facts['required'].values())}


def facts(**over):
    """Facts at the very start of a release: nothing exists but main."""
    t = trust()
    base = {'version': '0.70.0', 'main_head': MAIN, 'sha': MAIN, 'release': None, 'rel_head': None, 'gate': None,
            'trust': t, 'security': empty_security(t), 'candidate_tag': False,
            'candidate': None, 'evidence': None, 'coordinators': [{'actor_id': 1, 'app_id': None,
                                                                   'installation_id': None}],
            'app_id_var': '', 'producers': {}}
    base.update(over)
    return base


def bound():
    return {'coordinators': [{'actor_id': 1, 'app_id': 4242, 'installation_id': 99}], 'app_id_var': '4242'}


def at_gate(**over):
    return facts(rel_head=S, sha=S, **over)


GATE_OK = {'run_id': 11, 'attempt': 1, 'status': 'completed', 'conclusion': 'success'}
CAND_OK = {'run_id': 21, 'attempt': 2, 'status': 'completed', 'conclusion': 'success', 'artifact_id': 31}
EVID_OK = {'run_id': 41, 'attempt': 1, 'artifact_id': 51, 'record_sha256': 'c' * 64}


def at_security(**over):
    return at_gate(gate=GATE_OK, **over)


def at_candidate(**over):
    f = at_security(**over)
    f['security'] = passing_security(f['trust'])
    return f


def at_evidence(**over):
    return at_candidate(candidate_tag=True, candidate=CAND_OK, **over)


def at_release(**over):
    return at_evidence(evidence=EVID_OK, **over)


def states(plan):
    return [(row['stage'], row['state']) for row in plan['stages']]


class StageTests(unittest.TestCase):
    def test_published_release_is_done_and_the_action_is_none(self):
        plan = ra.decide(facts(release={'draft': False}))
        self.assertEqual(plan['next_action'], {'kind': 'none', 'text': 'none'})
        self.assertEqual(states(plan)[0], ('published', 'done'))
        self.assertEqual({s for _, s in states(plan)[1:]}, {'skipped'})
        self.assertEqual(plan['mode'], 'dry-run')

    def test_a_draft_release_is_not_published(self):
        plan = ra.decide(facts(release={'draft': True}))
        self.assertEqual(states(plan)[:2], [('published', 'open'), ('rel', 'todo')])

    def test_missing_rel_branch_is_the_first_action_at_main_head(self):
        plan = ra.decide(facts())
        self.assertEqual(plan['sha'], MAIN)
        self.assertEqual(plan['stages'][1]['stage'], 'rel')
        self.assertEqual(plan['stages'][1]['state'], 'todo')
        self.assertEqual(plan['next_action']['held_action'], 'push rel/0.70.0 at ' + MAIN)
        self.assertEqual(states(plan)[2:], [(n, 'pending') for n in ('gate', 'security', 'candidate', 'evidence',
                                                                      'release')])

    def test_gate_absent_or_in_progress_waits(self):
        for gate in (None, {'run_id': 11, 'attempt': 1, 'status': 'in_progress', 'conclusion': None},
                     {'run_id': 11, 'attempt': 1, 'status': 'queued', 'conclusion': None}):
            with self.subTest(gate=gate):
                plan = ra.decide(at_gate(gate=gate))
                self.assertEqual(plan['next_action'], {'kind': 'wait', 'text': 'wait'})
                self.assertEqual(states(plan)[2], ('gate', 'wait'))

    def test_gate_failure_holds_and_success_passes(self):
        plan = ra.decide(at_gate(gate=dict(GATE_OK, conclusion='failure')))
        self.assertEqual(plan['next_action']['kind'], 'hold')
        self.assertEqual(states(plan)[2], ('gate', 'hold'))
        self.assertTrue(any(h['kind'] == 'gate' for h in plan['holds']))
        plan = ra.decide(at_gate(gate=GATE_OK))
        self.assertEqual(states(plan)[2:4], [('gate', 'done'), ('security', 'wait')])

    def security_with(self, path_index=0, **over):
        """At the security stage with every workflow passing except one, which `over` changes."""
        f = at_security()
        f['security'] = passing_security(f['trust'])
        path = sorted(f['security'])[path_index]
        f['security'][path] = security_run(f['trust'], path, **over)
        return f, path

    def test_security_missing_waits_and_failed_holds(self):
        plan = ra.decide(at_security())
        self.assertEqual(plan['next_action']['kind'], 'wait')
        f, path = self.security_with(conclusion='failure', job_conclusion='failure')
        plan = ra.decide(f)
        self.assertEqual(plan['next_action']['kind'], 'hold')
        self.assertIn(path, plan['next_action']['text'])
        self.assertEqual(states(plan)[3], ('security', 'hold'))

    def test_security_a_newer_failure_over_an_older_success_holds(self):
        # The reader keeps only the newest completed run, so [newer failure, older success] reaches `decide` as the
        # failure; the reader test below pins that choice. An older success never clears it.
        f, path = self.security_with(run_id=9, conclusion='failure', job_conclusion='failure')
        plan = ra.decide(f)
        self.assertEqual(states(plan)[3], ('security', 'hold'))
        self.assertEqual(plan['next_action']['kind'], 'hold')
        reason = plan['next_action']['text']
        self.assertIn(path, reason)
        self.assertIn('run 9', reason)
        self.assertTrue(any(h['kind'] == 'security' for h in plan['holds']))

    def test_security_a_newer_run_in_progress_over_an_older_success_waits(self):
        f, _ = self.security_with(newer_in_progress=True)
        plan = ra.decide(f)
        self.assertEqual(states(plan)[3], ('security', 'wait'))
        self.assertEqual(plan['next_action']['kind'], 'wait')

    def test_security_newest_success_with_a_failed_named_job_holds(self):
        for conclusion in ('failure', 'cancelled', 'skipped', None):
            with self.subTest(job_conclusion=conclusion):
                f, path = self.security_with(run_id=12, job_conclusion=conclusion)
                plan = ra.decide(f)
                self.assertEqual(states(plan)[3], ('security', 'hold'))
                reason = plan['next_action']['text']
                self.assertIn(path, reason)
                self.assertIn('run 12', reason)
                self.assertTrue(any(name in reason for name, where in f['trust']['required'].items()
                                    if where == path))

    def test_security_a_missing_or_repeated_named_job_holds(self):
        f, path = self.security_with(run_id=13)
        job = sorted(f['security'][path]['jobs'])[0]
        f['security'][path]['jobs'][job] = []
        plan = ra.decide(f)
        self.assertEqual(states(plan)[3], ('security', 'hold'))
        self.assertIn(job, plan['next_action']['text'])
        self.assertIn('missing', plan['next_action']['text'])
        f['security'][path]['jobs'][job] = [{'status': 'completed', 'conclusion': 'success'}] * 2
        plan = ra.decide(f)
        self.assertEqual(states(plan)[3], ('security', 'hold'))
        self.assertIn('repeated', plan['next_action']['text'])
        del f['security'][path]['jobs'][job]
        self.assertEqual(states(ra.decide(f))[3], ('security', 'hold'))

    def test_security_a_hold_in_one_workflow_is_not_hidden_by_a_wait_in_another(self):
        f = at_security()
        f['security'] = passing_security(f['trust'])
        first, second = sorted(f['security'])[:2]
        f['security'][first] = security_run(f['trust'], first, conclusion='failure')
        f['security'][second] = no_security_run()
        self.assertEqual(states(ra.decide(f))[3], ('security', 'hold'))

    def test_security_every_required_job_passed_is_done(self):
        plan = ra.decide(at_candidate())
        self.assertEqual(states(plan)[3], ('security', 'done'))

    def test_missing_candidate_tag_is_a_push_action(self):
        plan = ra.decide(at_candidate())
        self.assertEqual(states(plan)[3:5], [('security', 'done'), ('candidate', 'todo')])
        self.assertEqual(plan['next_action']['held_action'], 'push candidate/v0.70.0 at ' + S)
        plan = ra.decide(at_candidate(**bound()))
        self.assertEqual(plan['next_action'], {'kind': 'push', 'text': 'push candidate/v0.70.0 at ' + S})

    def test_candidate_run_absent_or_running_waits_failed_holds_passed_records_ids(self):
        for run in (None, dict(CAND_OK, status='in_progress', conclusion=None, artifact_id=None)):
            with self.subTest(run=run):
                plan = ra.decide(at_candidate(candidate_tag=True, candidate=run))
                self.assertEqual(plan['next_action']['kind'], 'wait')
                self.assertEqual(states(plan)[4], ('candidate', 'wait'))
        plan = ra.decide(at_candidate(candidate_tag=True, candidate=dict(CAND_OK, conclusion='failure')))
        self.assertEqual((plan['next_action']['kind'], states(plan)[4]), ('hold', ('candidate', 'hold')))
        plan = ra.decide(at_evidence())
        self.assertEqual(plan['stages'][4]['record'], {'run_id': 21, 'attempt': 2, 'artifact_id': 31})

    def test_candidate_with_a_missing_artifact_holds_and_never_writes(self):
        run = dict(CAND_OK, artifact_id=None)
        for extra in ({}, bound()):
            with self.subTest(bound=bool(extra)):
                plan = ra.decide(at_candidate(candidate_tag=True, candidate=run, **extra))
                self.assertEqual((plan['next_action']['kind'], states(plan)[4]), ('hold', ('candidate', 'hold')))
                reason = ('the candidate artifact rdy-candidate-a2 of run 21 is missing or expired; '
                          'a fresh candidate run is needed')
                self.assertEqual(plan['next_action']['text'], 'hold: ' + reason)
                self.assertIn({'kind': 'candidate', 'reason': reason}, plan['holds'])
                self.assertNotIn('held_action', plan['next_action'])
                self.assertIsNone(plan['would_dispatch'])
                self.assertEqual(states(plan)[5:], [('evidence', 'pending'), ('release', 'pending')])

    def test_evidence_absent_names_the_dispatch_but_is_always_held(self):
        for extra in ({}, bound()):
            with self.subTest(bound=bool(extra)):
                plan = ra.decide(at_evidence(**extra))
                self.assertEqual(plan['next_action']['kind'], 'hold')
                self.assertEqual(plan['next_action']['held_action'], 'dispatch release-evidence')
                self.assertIn('no attestation producer', plan['next_action']['text'])
                dispatch = plan['would_dispatch']
                self.assertEqual((dispatch['workflow'], dispatch['ref']),
                                 ('release-evidence.yml', 'refs/tags/candidate/v0.70.0'))
                self.assertEqual(dispatch['inputs'], {
                    'version': '0.70.0', 'candidate_run_id': '21', 'candidate_run_attempt': '2',
                    'candidate_artifact_id': '31', 'attestation_gzip_b64': None, 'attestation_sha256': None,
                    'approval_runs': '[]'})

    def test_evidence_present_records_ids_and_record_hash(self):
        plan = ra.decide(at_release())
        self.assertEqual(plan['stages'][5]['state'], 'done')
        self.assertEqual(plan['stages'][5]['record'], {'run_id': 41, 'attempt': 1, 'artifact_id': 51,
                                                       'record_sha256': 'c' * 64})

    def test_release_action_names_every_id_and_empty_approvals(self):
        plan = ra.decide(at_release(**bound()))
        self.assertEqual(plan['next_action'], {'kind': 'dispatch', 'text': 'dispatch release.yml mode=live'})
        self.assertEqual(plan['would_dispatch'], {'workflow': 'release.yml', 'ref': 'refs/tags/candidate/v0.70.0',
                                                  'inputs': {
                                                      'mode': 'live', 'version': '0.70.0',
                                                      'candidate_run_id': '21', 'candidate_run_attempt': '2',
                                                      'candidate_artifact_id': '31', 'evidence_run_id': '41',
                                                      'evidence_run_attempt': '1', 'evidence_artifact_id': '51',
                                                      'evidence_sha256': 'c' * 64, 'approvals': '[]'}})

    def test_release_action_without_an_app_is_a_hold_that_keeps_the_dispatch_in_view(self):
        plan = ra.decide(at_release())
        self.assertEqual(plan['next_action']['kind'], 'hold')
        self.assertEqual(plan['next_action']['text'], 'hold: ' + APP_HOLD)
        self.assertEqual(plan['next_action']['held_action'], 'dispatch release.yml mode=live')
        self.assertEqual(plan['would_dispatch']['inputs']['approvals'], '[]')

    def test_decide_is_pure(self):
        f = at_release(**bound())
        before = copy.deepcopy(f)
        with mock.patch('subprocess.run', side_effect=AssertionError('no process')), \
                mock.patch('urllib.request.OpenerDirector.open', side_effect=AssertionError('no network')):
            first, second = ra.decide(f), ra.decide(f)
        self.assertEqual(f, before)
        self.assertEqual(first, second)
        json.dumps(first)

    def test_a_hold_never_becomes_an_advance(self):
        # Whatever the facts, an action is a push or a dispatch only when nothing holds it, and that needs a bound App.
        for build in (facts, at_gate, at_security, at_candidate, at_evidence, at_release):
            for extra in ({}, bound()):
                plan = ra.decide(build(**extra))
                with self.subTest(build=build.__name__, bound=bool(extra)):
                    if plan['next_action']['kind'] in ('push', 'dispatch'):
                        self.assertTrue(extra)
                        self.assertNotIn('held_action', plan['next_action'])
                    if not extra and plan['next_action']['kind'] == 'hold':
                        self.assertIn('hold', plan['next_action']['text'])
                    self.assertEqual(plan['mode'], 'dry-run')


class QualificationTests(unittest.TestCase):
    def test_trusted_pin_is_read_from_the_three_caller_workflows(self):
        texts = {n: text_of(n) for n in ra.CALLER_WORKFLOWS}
        self.assertEqual(ra.read_pin(texts), PIN)

    def test_pin_mismatch_across_the_three_files_is_refused(self):
        for name in ra.CALLER_WORKFLOWS:
            texts = {n: text_of(n) for n in ra.CALLER_WORKFLOWS}
            texts[name] = texts[name].replace(PIN, '0' * 40, 1) if name != 'release.yml' else \
                texts[name].replace('ref: ' + PIN, 'ref: ' + '1' * 40, 1)
            with self.subTest(file=name):
                with self.assertRaisesRegex(ra.Failure, 'pin differs'):
                    ra.read_pin(texts)

    def test_pin_must_be_a_literal_sha_in_every_file(self):
        texts = {n: text_of(n) for n in ra.CALLER_WORKFLOWS}
        texts['release-approval.yml'] = texts['release-approval.yml'].replace(PIN, '${{ vars.PIN }}')
        with self.assertRaises(ra.Failure):
            ra.read_pin(texts)
        texts = {n: text_of(n) for n in ra.CALLER_WORKFLOWS}
        texts['release-evidence.yml'] = re.sub(r'(?m)^\s+path: trusted\n', '', texts['release-evidence.yml'])
        with self.assertRaisesRegex(ra.Failure, 'no trusted checkout'):
            ra.read_pin(texts)

    def test_security_workflows_are_read_with_ast_from_the_fixture(self):
        required, events = ra.read_security_policy(FIXTURE.read_text())
        self.assertEqual(required[GATE_JOB], GATE_PATH)
        self.assertNotIn(FAST, required)
        self.assertEqual(len(required), 6)
        self.assertEqual(events, ['push', 'schedule', 'workflow_dispatch'])

    def test_names_resolve_and_nothing_is_imported_or_run(self):
        text = "GATE = '.github/workflows/gate.yml'\nBAD = open('/nonexistent')\nSECURITY_WORKFLOWS = {'A': GATE}\n" \
               "SECURITY_EVENTS = ('push',)\n"
        self.assertEqual(ra.read_security_policy(text), ({'A': '.github/workflows/gate.yml'}, ['push']))
        with self.assertRaises(ra.Failure):
            ra.read_security_policy("SECURITY_WORKFLOWS = {'A': unknown()}\nSECURITY_EVENTS = ('push',)\n")
        with self.assertRaises(ra.Failure):
            ra.read_security_policy("SECURITY_EVENTS = ('push',)\n")
        with self.assertRaises(ra.Failure):
            ra.read_security_policy('def (:\n')

    def test_job_names_come_from_the_workflow_files(self):
        self.assertIn('Core CI', ra.job_names(text_of('ci.yml')))
        self.assertIn('Release gate (x86_64-unknown-linux-gnu)', ra.job_names(text_of('gate.yml')))
        self.assertNotIn(FAST, ra.job_names(text_of('ci.yml')) + ra.job_names(text_of('gate.yml')))

    def test_matrix_job_names_expand_and_other_expressions_stay_literal(self):
        names = ra.job_names(text_of('security.yml'))
        self.assertIn('CodeQL (rust)', names)
        self.assertIn('CodeQL (actions)', names)
        self.assertNotIn('CodeQL (${{ matrix.language }})', names)
        text = 'jobs:\n  a:\n    name: "X (${{ matrix.os }})"\n    strategy:\n      matrix:\n        os: [one, two]\n' \
               '  b:\n    name: Y ${{ inputs.z }}\n  c:\n    name: Z ${{ matrix.q }}\nname: after\n'
        self.assertEqual(ra.job_names(text), ['X (one)', 'X (two)', 'Y ${{ inputs.z }}', 'Z ${{ matrix.q }}'])

    def old_parser_trust(self):
        """The base workflow files under a parser that still requires the job main no longer defines."""
        required, events = ra.read_security_policy(FIXTURE.read_text())
        required = dict(required, **{FAST: '.github/workflows/ci.yml'})
        paths = sorted(set(required.values()))
        return {'pin': PIN, 'required': required, 'events': events,
                'jobs': {path: ra.job_names(text_of(Path(path).name)) for path in paths}}

    def test_a_required_job_main_does_not_define_holds(self):
        """The parser requires a job that main no longer defines: the hold names it."""
        required, events = ra.read_security_policy(FIXTURE.read_text())
        required = dict(required, **{FAST: '.github/workflows/ci.yml'})
        paths = sorted(set(required.values()))
        t = {'pin': PIN, 'required': required, 'events': events,
             'jobs': {path: ra.job_names(text_of(Path(path).name)) for path in paths}}
        plan = ra.decide(at_security(trust=t, security=empty_security(t)))
        holds = [h for h in plan['holds'] if h['kind'] == 'trusted-parser']
        self.assertEqual([(h['pin'], h['job'], h['workflow']) for h in holds],
                         [(PIN, FAST, '.github/workflows/ci.yml')])
        self.assertIn(FAST, holds[0]['reason'])
        self.assertEqual(plan['next_action']['kind'], 'hold')
        self.assertEqual(states(plan)[3], ('security', 'hold'))

    def test_the_hold_is_listed_whatever_the_stage(self):
        plan = ra.decide(facts(trust=self.old_parser_trust()))
        self.assertEqual(plan['next_action']['text'], 'hold: ' + APP_HOLD)
        self.assertEqual([h['job'] for h in plan['holds'] if h['kind'] == 'trusted-parser'], [FAST])

    def test_no_hold_at_the_pin_with_the_base_files(self):
        """At the re-pinned signer every required job exists in the base workflow files."""
        required, events = ra.read_security_policy(FIXTURE.read_text())
        paths = sorted(set(required.values()))
        t = {'pin': PIN, 'required': required, 'events': events,
             'jobs': {path: ra.job_names(text_of(Path(path).name)) for path in paths}}
        self.assertIn(GATE_JOB, t['jobs'][GATE_PATH])
        plan = ra.decide(at_security(trust=t, security=empty_security(t)))
        self.assertEqual([h for h in plan['holds'] if h['kind'] == 'trusted-parser'], [])

    def test_no_qualification_hold_when_every_job_exists(self):
        plan = ra.decide(at_candidate())
        self.assertEqual([h for h in plan['holds'] if h['kind'] == 'trusted-parser'], [])


class BindingTests(unittest.TestCase):
    def holds(self, coordinators, var):
        plan = ra.decide(facts(coordinators=coordinators, app_id_var=var))
        return [h['reason'] for h in plan['holds'] if h['kind'] == 'app']

    def test_policy_binds_the_app_on_a_coordinator_other_than_the_founder(self):
        rows = ra.coordinators_of((ROOT / 'release-keys/evidence-policy.json').read_text())
        founder = [r for r in rows if r.get('actor_id') == 32169767]
        self.assertEqual(founder, [{'actor_id': 32169767, 'app_id': None, 'installation_id': None}])
        bound_rows = [r for r in rows if r.get('app_id') is not None and r.get('installation_id') is not None]
        self.assertEqual(bound_rows, [{'actor_id': 369616383, 'app_id': 6239579, 'installation_id': 193417365}])
        self.assertNotIn(bound_rows[0]['actor_id'], [r['actor_id'] for r in founder])
        # The App hold clears only with the repository variable that names the bound App.
        self.assertTrue(ra.app_bound(rows, '6239579'))
        self.assertTrue(ra.app_bound(rows, ' 6239579\n'))
        self.assertEqual(self.holds(rows, '6239579'), [])
        for var in ('', None, '123', '32169767', '369616383', '193417365'):
            with self.subTest(var=var):
                self.assertFalse(ra.app_bound(rows, var))
                self.assertEqual(self.holds(rows, var), [APP_HOLD])

    def test_binding_absent_null_ids_wrong_id_and_correct_id(self):
        self.assertEqual(self.holds([], '4242'), [APP_HOLD])
        self.assertEqual(self.holds([{'actor_id': 1, 'app_id': None, 'installation_id': 9}], '4242'), [APP_HOLD])
        self.assertEqual(self.holds([{'actor_id': 1, 'app_id': 4242, 'installation_id': None}], '4242'), [APP_HOLD])
        self.assertEqual(self.holds([{'actor_id': 1, 'app_id': 4243, 'installation_id': 9}], '4242'), [APP_HOLD])
        self.assertEqual(self.holds([{'actor_id': 1, 'app_id': 4242, 'installation_id': 9}], ''), [APP_HOLD])
        self.assertEqual(self.holds([{'actor_id': 1, 'app_id': 4242, 'installation_id': 9}], None), [APP_HOLD])
        self.assertEqual(self.holds([{'actor_id': 1, 'app_id': True, 'installation_id': 9}], 'True'), [APP_HOLD])
        self.assertEqual(self.holds([{'actor_id': 1, 'app_id': 4242, 'installation_id': 9}], '4242'), [])
        self.assertEqual(self.holds([{'actor_id': 2, 'app_id': None, 'installation_id': None},
                                     {'actor_id': 1, 'app_id': 4242, 'installation_id': 9}], ' 4242\n'), [])

    def test_every_write_action_is_held_until_the_app_is_bound(self):
        for build in (facts, at_candidate, at_release):
            plan = ra.decide(build())
            with self.subTest(build=build.__name__):
                self.assertEqual(plan['next_action']['kind'], 'hold')
                self.assertTrue(plan['next_action']['text'].startswith('hold: ' + APP_HOLD))


class AttestationTests(unittest.TestCase):
    def test_hold_names_all_four_producers_and_six_inputs(self):
        plan = ra.decide(at_release(**bound()))
        holds = [h for h in plan['holds'] if h['kind'] == 'attestation']
        self.assertEqual(len(holds), 1)
        self.assertEqual(holds[0]['missing'], ['tutorials', 'advisory', 'audit', 'export_receipt_body'])
        for word in ('tutorials', 'advisory_fetch', 'advisory_log', 'audit_reference', 'audit_body',
                     'export_receipt_body'):
            self.assertIn(word, holds[0]['reason'])

    def test_hold_is_present_in_every_stage_while_no_producer_is_declared(self):
        for build in (facts, at_gate, at_security, at_candidate, at_evidence, at_release):
            with self.subTest(build=build.__name__):
                plan = ra.decide(build(**bound()))
                self.assertEqual(sum(h['kind'] == 'attestation' for h in plan['holds']), 1)

    def test_an_existing_evidence_run_is_not_a_producer(self):
        plan = ra.decide(at_release(**bound()))
        self.assertTrue(any(h['kind'] == 'attestation' for h in plan['holds']))

    EXTERNAL = ['tutorials', 'audit', 'export_receipt_body']
    PRODUCED = {'advisory': {'run_id': 71, 'attempt': 1, 'artifact_id': 711}}

    def test_hold_with_the_advisory_produced_names_exactly_the_three_external_groups(self):
        plan = ra.decide(at_release(producers=dict(self.PRODUCED), **bound()))
        holds = [h for h in plan['holds'] if h['kind'] == 'attestation']
        self.assertEqual(len(holds), 1)
        self.assertEqual(holds[0]['missing'], self.EXTERNAL)
        self.assertEqual(sorted(holds[0]['external']), sorted(self.EXTERNAL))
        for word in ('advisory_fetch', 'advisory_log'):
            self.assertNotIn(word, holds[0]['reason'])
        for group in self.EXTERNAL:
            self.assertIn(group, holds[0]['reason'])
            self.assertIn(holds[0]['external'][group], holds[0]['reason'])

    def test_each_external_group_states_its_contract_from_the_plan(self):
        plan = ra.decide(at_release(producers=dict(self.PRODUCED), **bound()))
        contracts = [h for h in plan['holds'] if h['kind'] == 'attestation'][0]['external']
        self.assertIn('fresh LLM agent session per target', contracts['tutorials'])
        self.assertIn('model credential', contracts['tutorials'])
        self.assertIn('tutorial transcripts', contracts['audit'])
        self.assertIn('provenance review', contracts['audit'])
        self.assertIn('rdy-design', contracts['export_receipt_body'])
        self.assertIn('Actions cannot read', contracts['export_receipt_body'])

    def test_the_hold_names_the_three_external_groups_whatever_the_facts(self):
        for build in (facts, at_gate, at_security, at_candidate, at_evidence, at_release):
            for producers in ({}, dict(self.PRODUCED)):
                with self.subTest(build=build.__name__, produced=bool(producers)):
                    plan = ra.decide(build(producers=producers, **bound()))
                    hold = [h for h in plan['holds'] if h['kind'] == 'attestation'][0]
                    self.assertEqual([g for g in hold['missing'] if g in self.EXTERNAL], self.EXTERNAL)
                    self.assertEqual('advisory' in hold['missing'], not producers)

    def test_a_producer_fact_never_clears_an_external_group(self):
        everything = {name: {'run_id': 1} for name, _ in ra.PRODUCER_INPUTS}
        plan = ra.decide(at_release(producers=everything, **bound()))
        hold = [h for h in plan['holds'] if h['kind'] == 'attestation'][0]
        self.assertEqual(hold['missing'], self.EXTERNAL)

    def test_the_evidence_action_stays_held_while_an_external_group_is_missing(self):
        plan = ra.decide(at_evidence(producers=dict(self.PRODUCED), **bound()))
        self.assertEqual(plan['next_action']['kind'], 'hold')
        self.assertEqual(plan['next_action']['held_action'], 'dispatch release-evidence')
        for group in self.EXTERNAL:
            self.assertIn(group, plan['next_action']['text'])
        self.assertNotIn('advisory', plan['next_action']['text'])
        # the attestation is never built: the dispatch still names both inputs empty
        inputs = plan['would_dispatch']['inputs']
        self.assertEqual((inputs['attestation_gzip_b64'], inputs['attestation_sha256']), (None, None))

    def test_the_summary_lists_the_external_contracts(self):
        text = ra.render_summary(ra.decide(at_release(producers=dict(self.PRODUCED), **bound())))
        for group in self.EXTERNAL:
            self.assertIn(group, text)
        self.assertIn('fresh LLM agent session per target', text)

    def test_the_script_never_builds_an_attestation(self):
        source = code_of(SCRIPT.read_text())
        for word in ('import gzip', 'b64encode', 'base64', 'prepare_dispatch', 'release_producers', 'zlib'):
            self.assertNotIn(word, source)


class ReaderTests(unittest.TestCase):
    def test_workspace_version(self):
        self.assertRegex(ra.workspace_version((ROOT / 'Cargo.toml').read_text()), r'^0\.\d+\.0$')
        self.assertEqual(ra.workspace_version('[package]\nversion = "9.9.9"\n[workspace.package]\n'
                                              'edition = "2024"\nversion = "0.5.0"\n[dependencies]\nversion = "1"\n'),
                         '0.5.0')
        with self.assertRaises(ra.Failure):
            ra.workspace_version('[package]\nversion = "1.0.0"\n')


class FakeTransport:
    """A GET-only transport that answers from a table of path -> (status, JSON) and records every request."""

    def __init__(self, table, blobs=None):
        self.table, self.blobs, self.calls = table, blobs or {}, []

    def get(self, url, limit, authenticated=True, redirect=False):
        self.calls.append((url, authenticated))
        if url in self.blobs:
            return self.blobs[url]
        path = url[len(ra.API + '/repos/o/r'):]
        for key, (status, value) in self.table.items():
            if path == key or path.split('?')[0] == key:
                body = json.dumps(value).encode()
                return status, ({'Location': 'https://blob.example/z'} if status == 302 else {}), body
        if re.fullmatch(r'/actions/workflows/[a-z-]+\.yml/runs', path.split('?')[0]):
            return 200, {}, b'{"workflow_runs": []}'
        return 404, {}, b'{}'


def run_row(run_id, **over):
    row = {'id': run_id, 'run_attempt': 1, 'status': 'completed', 'conclusion': 'success', 'event': 'push',
           'head_sha': S, 'head_branch': 'rel/0.70.0', 'created_at': '2026-12-15T00:00:%02dZ' % (run_id % 60)}
    row.update(over)
    return row


def checkout_show(extra=None):
    """`show(rev, path)` over the working tree, the fixture pin text and optional overrides."""
    files = dict(extra or {})

    def show(rev, path):
        if (rev, path) in files:
            return files[(rev, path)]
        if rev == PIN and path == ra.ELIGIBILITY_PATH:
            return FIXTURE.read_text()
        if rev == PIN:
            raise ra.Failure('git show failed')
        return (ROOT / path).read_text()
    return show


class ReadFactsTests(unittest.TestCase):
    def read(self, table, blobs=None, version='0.70.0', main_head=MAIN, var=''):
        transport = FakeTransport(table, blobs)
        api = ra.Api(transport, 'o/r')
        return ra.read_facts(api, checkout_show(), main_head, version, var), transport

    def test_start_of_a_release_reads_main_and_makes_only_gets(self):
        f, transport = self.read({})
        self.assertEqual((f['version'], f['sha'], f['rel_head'], f['gate'], f['candidate_tag']),
                         ('0.70.0', MAIN, None, None, False))
        self.assertEqual(f['trust']['pin'], PIN)
        self.assertEqual(f['trust']['required'][GATE_JOB], GATE_PATH)
        self.assertIn(GATE_JOB, f['trust']['jobs'][GATE_PATH])
        self.assertNotIn(FAST, f['trust']['required'])
        self.assertTrue(transport.calls)
        plan = ra.decide(f)
        self.assertEqual(plan['next_action']['held_action'], 'push rel/0.70.0 at ' + MAIN)
        kinds = {h['kind'] for h in plan['holds']}
        self.assertEqual(kinds, {'app', 'attestation'})

    def test_version_defaults_to_the_workspace_version(self):
        f, _ = self.read({}, version='')
        self.assertEqual(f['version'], ra.workspace_version((ROOT / 'Cargo.toml').read_text()))

    def test_bad_version_input_is_a_failed_read(self):
        for bad in ('0.70', '../x', '0.70.0 ', 'v0.70.0', '0.70.0/../../x'):
            with self.subTest(bad=bad):
                with self.assertRaises(ra.Failure):
                    self.read({}, version=bad)

    def test_whole_chain_from_rest_facts(self):
        table = {
            '/releases/tags/v0.70.0': (404, {}),
            '/git/ref/heads/rel/0.70.0': (200, {'object': {'sha': S}}),
            '/git/ref/tags/candidate/v0.70.0': (200, {'object': {'sha': S}}),
            '/actions/workflows/gate.yml/runs': (200, {'workflow_runs': [
                run_row(2, conclusion='failure'), run_row(5), run_row(3, head_branch='rel/0.71.0')]}),
            '/actions/workflows/ci.yml/runs': (200, {'workflow_runs': [
                run_row(60, event='push', head_branch='main'), run_row(61, event='pull_request')]}),
            '/actions/workflows/security.yml/runs': (200, {'workflow_runs': [run_row(70, event='schedule')]}),
            '/actions/runs/60/jobs': (200, {'jobs': [{'name': 'Core CI', 'status': 'completed',
                                                       'conclusion': 'success'}]}),
            '/actions/runs/61/jobs': (200, {'jobs': [{'name': 'Core CI', 'status': 'completed',
                                                       'conclusion': 'success'}]}),
            '/actions/runs/5/jobs': (200, {'jobs': [{'name': GATE_JOB, 'status': 'completed',
                                                      'conclusion': 'success'}]}),
            '/actions/runs/70/jobs': (200, {'jobs': [{'name': 'Core security', 'status': 'completed',
                                                       'conclusion': 'failure'}]}),
            '/actions/workflows/release-candidate.yml/runs': (200, {'workflow_runs': [
                run_row(80, run_attempt=2, head_branch='candidate/v0.70.0')]}),
            '/actions/runs/80/artifacts': (200, {'artifacts': [
                {'id': 801, 'name': 'rdy-candidate-a1', 'expired': False},
                {'id': 802, 'name': 'rdy-candidate-a2', 'expired': False}]}),
            '/actions/workflows/release-evidence.yml/runs': (200, {'workflow_runs': [
                run_row(90, event='workflow_dispatch', head_branch='candidate/v0.70.0')]}),
            '/actions/runs/90/artifacts': (200, {'artifacts': [
                {'id': 901, 'name': 'release-evidence-90-a1', 'expired': False}]}),
            '/actions/artifacts/901/zip': (302, {}),
        }
        record = b'{"record": true}'
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, 'w') as z:
            z.writestr('release-record.json', record)
        import hashlib
        blobs = {'https://blob.example/z': (200, {}, buf.getvalue())}
        f, transport = self.read(table, blobs)
        self.assertEqual((f['sha'], f['rel_head']), (S, S))
        self.assertEqual(f['gate']['run_id'], 5)
        self.assertEqual(f['candidate'], {'run_id': 80, 'attempt': 2, 'status': 'completed',
                                          'conclusion': 'success', 'artifact_id': 802})
        self.assertEqual(f['evidence'], {'run_id': 90, 'attempt': 1, 'artifact_id': 901,
                                         'record_sha256': hashlib.sha256(record).hexdigest()})
        ci, security = f['security']['.github/workflows/ci.yml'], f['security']['.github/workflows/security.yml']
        self.assertEqual((ci['run_id'], ci['conclusion'], ci['newer_in_progress']), (60, 'success', False))
        self.assertEqual(ci['jobs']['Core CI'], [{'status': 'completed', 'conclusion': 'success'}])
        self.assertEqual(ci['jobs'], {'Core CI': [{'status': 'completed', 'conclusion': 'success'}]})
        gate = f['security'][GATE_PATH]
        self.assertEqual((gate['run_id'], gate['conclusion']), (5, 'success'))
        self.assertEqual(gate['jobs'], {GATE_JOB: [{'status': 'completed', 'conclusion': 'success'}]})
        self.assertEqual((security['run_id'], security['conclusion']), (70, 'success'))
        self.assertEqual(security['jobs']['Core security'], [{'status': 'completed', 'conclusion': 'failure'}])
        self.assertEqual(security['jobs']['CodeQL (rust)'], [])
        # the artifact bytes come from the redirect target without the token
        self.assertIn(('https://blob.example/z', False), transport.calls)
        self.assertTrue(all(url.startswith(ra.API + '/repos/o/r/') or url == 'https://blob.example/z'
                            for url, _ in transport.calls))

    SECURITY_PATH = '.github/workflows/security.yml'

    def security_table(self, runs, jobs=None):
        table = {'/git/ref/heads/rel/0.70.0': (200, {'object': {'sha': S}}),
                 '/actions/workflows/security.yml/runs': (200, {'workflow_runs': runs})}
        for run in runs:
            table['/actions/runs/%d/jobs' % run['id']] = (200, {'jobs': (jobs or {}).get(run['id'], [
                {'name': name, 'status': 'completed', 'conclusion': 'success'}
                for name in ('CodeQL (actions)', 'CodeQL (rust)', 'Core security',
                             'Dependency, secret and workflow policy')])})
        return table

    def security_of(self, runs, jobs=None):
        f, _ = self.read(self.security_table(runs, jobs))
        return f, f['security'][self.SECURITY_PATH]

    def test_security_takes_the_newest_completed_allowed_run_by_run_id_not_an_older_success(self):
        runs = [run_row(30), run_row(31, conclusion='failure'), run_row(29)]
        f, entry = self.security_of(runs)
        self.assertEqual((entry['run_id'], entry['conclusion'], entry['newer_in_progress']), (31, 'failure', False))
        others = passing_security(trust())
        others[self.SECURITY_PATH] = entry
        plan = ra.decide(at_security(security=others))
        self.assertEqual(states(plan)[3], ('security', 'hold'))
        self.assertIn('run 31', plan['next_action']['text'])

    def test_security_run_id_decides_not_the_clock(self):
        runs = [run_row(40, created_at='2026-12-15T09:00:00Z'),
                run_row(41, conclusion='failure', created_at='2026-12-15T01:00:00Z')]
        _, entry = self.security_of(runs)
        self.assertEqual((entry['run_id'], entry['conclusion']), (41, 'failure'))

    def test_security_a_newer_run_in_progress_is_recorded(self):
        runs = [run_row(50), run_row(51, status='in_progress', conclusion=None)]
        f, entry = self.security_of(runs)
        self.assertEqual((entry['run_id'], entry['newer_in_progress']), (50, True))
        others = passing_security(trust())
        others[self.SECURITY_PATH] = entry
        self.assertEqual(states(ra.decide(at_security(security=others)))[3], ('security', 'wait'))
        # an older run in progress does not block a newer completed run
        _, entry = self.security_of([run_row(52, status='in_progress', conclusion=None), run_row(53)])
        self.assertEqual((entry['run_id'], entry['newer_in_progress']), (53, False))

    def test_security_a_run_of_another_event_or_sha_does_not_count(self):
        runs = [run_row(60), run_row(61, event='pull_request', conclusion='failure'),
                run_row(62, conclusion='failure', head_sha='c' * 40),
                run_row(63, event='pull_request', status='in_progress', conclusion=None)]
        _, entry = self.security_of(runs)
        self.assertEqual((entry['run_id'], entry['conclusion'], entry['newer_in_progress']), (60, 'success', False))

    def test_security_no_completed_run_is_recorded_as_none(self):
        _, entry = self.security_of([run_row(70, status='queued', conclusion=None)])
        self.assertEqual((entry['run_id'], entry['jobs']), (None, {}))
        _, entry = self.security_of([])
        self.assertEqual((entry['run_id'], entry['jobs']), (None, {}))

    def test_security_records_only_the_required_jobs_of_the_newest_run_with_repeats_and_gaps(self):
        job = lambda name, conclusion='success': {'name': name, 'status': 'completed', 'conclusion': conclusion}
        _, entry = self.security_of([run_row(80)], {80: [job('Core security', 'failure'), job('Core security'),
                                                         job('CodeQL (rust)'), job('Unrelated')]})
        self.assertEqual(len(entry['jobs']['Core security']), 2)
        self.assertEqual(len(entry['jobs']['CodeQL (rust)']), 1)
        self.assertEqual(entry['jobs']['CodeQL (actions)'], [])
        self.assertNotIn('Unrelated', entry['jobs'])

    ATTESTATION = '/actions/workflows/release-attestation-inputs.yml/runs'

    def producer_table(self, runs, artifacts=None, tag=True):
        table = {'/git/ref/heads/rel/0.70.0': (200, {'object': {'sha': S}}),
                 self.ATTESTATION: (200, {'workflow_runs': runs})}
        if tag:
            table['/git/ref/tags/candidate/v0.70.0'] = (200, {'object': {'sha': S}})
        for run in runs:
            table['/actions/runs/%d/artifacts' % run['id']] = (200, {'artifacts': artifacts if artifacts is not None else [
                {'id': run['id'] * 10, 'name': 'rdy-attestation-advisory-a%d' % run['run_attempt'],
                 'expired': False}]})
        return table

    def advisory_of(self, runs, artifacts=None, tag=True):
        f, transport = self.read(self.producer_table(runs, artifacts, tag))
        return f['producers'].get('advisory'), f, transport

    def attestation_run(self, run_id, **over):
        return run_row(run_id, head_branch='candidate/v0.70.0', **over)

    def test_the_advisory_is_produced_only_by_a_successful_run_at_s_with_its_artifact(self):
        produced, f, transport = self.advisory_of([self.attestation_run(71, run_attempt=2)],
                                                  [{'id': 712, 'name': 'rdy-attestation-advisory-a2',
                                                    'expired': False},
                                                   {'id': 711, 'name': 'rdy-attestation-advisory-a1',
                                                    'expired': False}])
        self.assertEqual(produced, {'run_id': 71, 'attempt': 2, 'artifact_id': 712})
        self.assertEqual(set(f['producers']), {'advisory'})
        self.assertTrue(all(url.startswith(ra.API + '/repos/o/r/') for url, _ in transport.calls))
        plan = ra.decide(dict(f, gate=GATE_OK, trust=trust(), security=passing_security(trust()),
                              candidate=CAND_OK))
        hold = [h for h in plan['holds'] if h['kind'] == 'attestation'][0]
        self.assertEqual(hold['missing'], ['tutorials', 'audit', 'export_receipt_body'])

    def test_a_run_that_did_not_succeed_leaves_the_advisory_missing_and_never_fails_the_read(self):
        for over in (dict(conclusion='failure'), dict(conclusion='cancelled'), dict(conclusion='skipped'),
                     dict(status='in_progress', conclusion=None), dict(status='queued', conclusion=None)):
            with self.subTest(over=over):
                produced, f, _ = self.advisory_of([self.attestation_run(72, **over)])
                self.assertFalse(produced)
                self.assertEqual(f['producers'], {})

    def test_a_run_at_another_sha_branch_or_event_does_not_count(self):
        for over in (dict(head_sha='c' * 40), dict(head_branch='candidate/v0.71.0'), dict(head_branch='main'),
                     dict(head_branch='rel/0.70.0'), dict(event='workflow_dispatch'), dict(event='pull_request')):
            with self.subTest(over=over):
                run = run_row(73, head_branch='candidate/v0.70.0')
                run.update(over)
                produced, _, _ = self.advisory_of([run])
                self.assertFalse(produced)

    def test_a_missing_or_expired_artifact_leaves_the_advisory_missing_and_never_fails_the_read(self):
        for artifacts in ([], [{'id': 1, 'name': 'rdy-attestation-advisory-a2', 'expired': False}],
                          [{'id': 2, 'name': 'rdy-attestation-advisory-a1', 'expired': True}],
                          [{'id': 3, 'name': 'something-else', 'expired': False}]):
            with self.subTest(artifacts=artifacts):
                produced, _, _ = self.advisory_of([self.attestation_run(74)], artifacts)
                self.assertFalse(produced)

    def test_the_newest_run_decides_not_an_older_success(self):
        runs = [self.attestation_run(76), self.attestation_run(77, conclusion='failure'), self.attestation_run(75)]
        produced, _, _ = self.advisory_of(runs)
        self.assertFalse(produced)
        runs = [self.attestation_run(78, status='in_progress', conclusion=None), self.attestation_run(75)]
        produced, _, _ = self.advisory_of(runs)
        self.assertFalse(produced)
        produced, _, _ = self.advisory_of([self.attestation_run(79, conclusion='failure'), self.attestation_run(80)])
        self.assertEqual(produced['run_id'], 80)

    def test_without_a_candidate_tag_nothing_is_read_and_the_advisory_is_missing(self):
        produced, _, transport = self.advisory_of([self.attestation_run(81)], tag=False)
        self.assertFalse(produced)
        self.assertFalse([url for url, _ in transport.calls if 'release-attestation-inputs' in url])

    def test_an_unreadable_producer_run_list_is_a_failed_read_but_a_missing_artifact_is_not(self):
        table = self.producer_table([self.attestation_run(82)])
        table[self.ATTESTATION] = (500, {})
        with self.assertRaises(ra.Failure):
            self.read(table)
        table = self.producer_table([self.attestation_run(82)])
        table['/actions/runs/82/artifacts'] = (500, {})
        with self.assertRaises(ra.Failure):
            self.read(table)

    def test_candidate_artifact_missing_or_expired_is_a_fact_not_a_failure(self):
        for artifacts in ([], [{'id': 801, 'name': 'rdy-candidate-a1', 'expired': False}],
                          [{'id': 802, 'name': 'rdy-candidate-a2', 'expired': True}]):
            with self.subTest(artifacts=artifacts):
                table = {'/git/ref/heads/rel/0.70.0': (200, {'object': {'sha': S}}),
                         '/git/ref/tags/candidate/v0.70.0': (200, {'object': {'sha': S}}),
                         '/actions/workflows/release-candidate.yml/runs': (200, {'workflow_runs': [
                             run_row(80, run_attempt=2, head_branch='candidate/v0.70.0')]}),
                         '/actions/runs/80/artifacts': (200, {'artifacts': artifacts})}
                f, _ = self.read(table)
                self.assertEqual(f['candidate'], {'run_id': 80, 'attempt': 2, 'status': 'completed',
                                                  'conclusion': 'success', 'artifact_id': None})
                plan = ra.decide(dict(f, gate=GATE_OK, trust=trust(), security=passing_security(trust())))
                self.assertEqual(states(plan)[4], ('candidate', 'hold'))
                self.assertIn('the candidate artifact rdy-candidate-a2 of run 80 is missing or expired; '
                              'a fresh candidate run is needed', plan['next_action']['text'])

    def test_other_failed_artifact_reads_still_fail(self):
        base = {'/git/ref/heads/rel/0.70.0': (200, {'object': {'sha': S}}),
                '/git/ref/tags/candidate/v0.70.0': (200, {'object': {'sha': S}}),
                '/actions/workflows/release-candidate.yml/runs': (200, {'workflow_runs': [
                    run_row(80, run_attempt=2, head_branch='candidate/v0.70.0')]})}
        with self.assertRaises(ra.Failure):
            self.read(dict(base, **{'/actions/runs/80/artifacts': (500, {})}))
        with self.assertRaises(ra.Failure):
            self.read(dict(base, **{'/actions/runs/80/artifacts': (200, {'artifacts': 'x'})}))
        twice = [{'id': 1, 'name': 'rdy-candidate-a2', 'expired': False},
                 {'id': 2, 'name': 'rdy-candidate-a2', 'expired': False}]
        with self.assertRaises(ra.Failure):
            self.read(dict(base, **{'/actions/runs/80/artifacts': (200, {'artifacts': twice})}))

    def test_evidence_zip_without_the_record_member_is_a_failed_read(self):
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, 'w') as z:
            z.writestr('other.json', b'{}')
        api = ra.Api(FakeTransport({'/actions/artifacts/9/zip': (302, {})},
                                   {'https://blob.example/z': (200, {}, buf.getvalue())}), 'o/r')
        with self.assertRaisesRegex(ra.Failure, 'no readable release-record.json'):
            api.record_sha256(9)

    def test_a_failed_read_is_a_failure_not_an_empty_fact(self):
        for status in (401, 403, 500):
            with self.subTest(status=status):
                with self.assertRaises(ra.Failure):
                    self.read({'/git/ref/heads/rel/0.70.0': (status, {})})

    def test_missing_trusted_file_at_the_pin_is_a_failed_read(self):
        api = ra.Api(FakeTransport({}), 'o/r')

        def show(rev, path):
            if rev == PIN:
                raise ra.Failure('git show ' + rev + ':' + path + ' failed')
            return (ROOT / path).read_text()
        with self.assertRaises(ra.Failure):
            ra.read_facts(api, show, MAIN, '0.70.0', '')

    def test_the_transport_has_only_get(self):
        for cls in (ra.Transport, ra.Api):
            names = {n for n in dir(cls) if not n.startswith('_')}
            self.assertFalse({'post', 'put', 'patch', 'delete', 'request', 'dispatch', 'create'} & names)


class MainTests(unittest.TestCase):
    def run_main(self, env, argv=('plan',), **patches):
        out, err = io.StringIO(), io.StringIO()
        with mock.patch('sys.stdout', out), mock.patch('sys.stderr', err):
            code = ra.main(list(argv), env)
        return code, out.getvalue(), err.getvalue()

    def test_a_failed_read_exits_1_with_the_reason_and_prints_no_plan(self):
        with mock.patch.object(ra, 'git_head', return_value=MAIN), \
                mock.patch.object(ra.Api, '_json', side_effect=ra.Failure('GET /x answered 500')):
            code, out, err = self.run_main({'GITHUB_TOKEN': 't', 'INPUT_VERSION': '0.70.0'})
        self.assertEqual((code, out), (1, ''))
        self.assertEqual(err, 'release advance: GET /x answered 500\n')

    def test_no_token_exits_1(self):
        code, out, err = self.run_main({})
        self.assertEqual((code, out), (1, ''))
        self.assertTrue(err.startswith('release advance: '))

    def test_a_candidate_with_a_missing_artifact_exits_0_with_a_hold_and_no_write(self):
        table = {'/git/ref/heads/rel/0.70.0': (200, {'object': {'sha': S}}),
                 '/git/ref/tags/candidate/v0.70.0': (200, {'object': {'sha': S}}),
                 '/actions/workflows/gate.yml/runs': (200, {'workflow_runs': [run_row(11)]}),
                 '/actions/workflows/release-candidate.yml/runs': (200, {'workflow_runs': [
                     run_row(80, run_attempt=2, head_branch='candidate/v0.70.0')]}),
                 '/actions/runs/80/artifacts': (200, {'artifacts': []})}
        transport = FakeTransport(table)
        # Every required job passes at S, from the job lists a fake run reports.
        for path in ('ci', 'security'):
            table['/actions/workflows/%s.yml/runs' % path] = (200, {'workflow_runs': [run_row(90 if path == 'ci' else 91)]})
        every = [{'name': n, 'status': 'completed', 'conclusion': 'success'} for n in trust()['required']]
        table['/actions/runs/90/jobs'] = (200, {'jobs': every})
        table['/actions/runs/91/jobs'] = (200, {'jobs': every})
        table['/actions/runs/11/jobs'] = (200, {'jobs': every})
        shown = checkout_show()
        with mock.patch.object(ra, 'git_head', return_value=MAIN), mock.patch.object(ra, 'git_show', shown), \
                mock.patch.object(ra, 'Transport', lambda token: transport), \
                mock.patch.object(ra, 'REPOSITORY', 'o/r'):
            code, out, err = self.run_main({'GITHUB_TOKEN': 't', 'INPUT_VERSION': '0.70.0'})
        self.assertEqual((code, err), (0, ''))
        plan = json.loads(out)
        self.assertEqual([(r['stage'], r['state']) for r in plan['stages']][2:6],
                         [('gate', 'done'), ('security', 'done'), ('candidate', 'hold'), ('evidence', 'pending')])
        self.assertEqual(plan['next_action']['kind'], 'hold')
        self.assertIsNone(plan['would_dispatch'])
        self.assertNotIn(plan['next_action']['kind'], ('push', 'dispatch'))
        self.assertTrue(all(url.startswith(ra.API + '/repos/o/r/') for url, _ in transport.calls))

    def test_a_produced_advisory_exits_0_and_the_hold_names_only_the_external_groups(self):
        table = {'/git/ref/heads/rel/0.70.0': (200, {'object': {'sha': S}}),
                 '/git/ref/tags/candidate/v0.70.0': (200, {'object': {'sha': S}}),
                 '/actions/workflows/release-attestation-inputs.yml/runs': (200, {'workflow_runs': [
                     run_row(71, head_branch='candidate/v0.70.0')]}),
                 '/actions/runs/71/artifacts': (200, {'artifacts': [
                     {'id': 711, 'name': 'rdy-attestation-advisory-a1', 'expired': False}]})}
        with mock.patch.object(ra, 'git_head', return_value=MAIN), mock.patch.object(ra, 'git_show', checkout_show()), \
                mock.patch.object(ra, 'Transport', lambda token: FakeTransport(table)), \
                mock.patch.object(ra, 'REPOSITORY', 'o/r'):
            code, out, err = self.run_main({'GITHUB_TOKEN': 't', 'INPUT_VERSION': '0.70.0'})
        self.assertEqual((code, err), (0, ''))
        hold = [h for h in json.loads(out)['holds'] if h['kind'] == 'attestation'][0]
        self.assertEqual(hold['missing'], ['tutorials', 'audit', 'export_receipt_body'])

    def test_a_hold_exits_0_with_one_json_object_and_a_summary(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            summary = Path(tmp) / 'summary.md'
            with mock.patch.object(ra, 'git_head', return_value=MAIN), \
                    mock.patch.object(ra, 'git_show', checkout_show()), \
                    mock.patch.object(ra, 'Transport', lambda token: FakeTransport({})), \
                    mock.patch.object(ra, 'REPOSITORY', 'o/r'):
                code, out, err = self.run_main({'GITHUB_TOKEN': 't', 'INPUT_VERSION': '0.70.0'},
                                               ('plan', '--summary', str(summary)))
            text = summary.read_text()
        self.assertEqual((code, err), (0, ''))
        plan = json.loads(out)
        self.assertEqual((plan['mode'], plan['version'], plan['sha']), ('dry-run', '0.70.0', MAIN))
        self.assertEqual(plan['next_action']['kind'], 'hold')
        self.assertIn('| rel | todo |', text)
        self.assertNotIn(FAST, text)
        self.assertIn(APP_HOLD, text)
        self.assertIn('attestation producer', text)


class WorkflowPolicyTests(unittest.TestCase):
    TEXT = text_of('release-advance.yml')
    CODE = code_of(TEXT)

    def test_triggers_are_schedule_and_dispatch_with_one_optional_version_input(self):
        on = re.search(r'(?m)^on:\n((?:  .*\n|\s*\n)+)', self.TEXT).group(1)
        self.assertEqual(re.findall(r'(?m)^  ([a-z_]+):', on), ['schedule', 'workflow_dispatch'])
        self.assertIn('- cron: "*/30 * * * *"', on)
        self.assertEqual(re.findall(r'(?m)^      ([a-z_]+):\n        description', on), ['version'])
        self.assertRegex(on, r'version:\n        description: .*\n        type: string\n        required: false')
        for word in ('pull_request', 'push:', 'workflow_run', 'workflow_call', 'repository_dispatch'):
            self.assertNotIn(word, on)

    def test_permissions_and_shape(self):
        self.assertRegex(self.TEXT, r'(?m)^permissions: \{\}$')
        self.assertEqual(re.findall(r'(?m)^  ([A-Za-z0-9_-]+):\n    name:', self.TEXT), ['advance'])
        self.assertIn('    runs-on: ubuntu-24.04\n    timeout-minutes: 10\n    permissions:\n      actions: read\n'
                      '      contents: read\n    steps:', self.TEXT)
        self.assertEqual(re.findall(r'(?m)^\s+([a-z-]+): (read|write|none)$', self.CODE),
                         [('actions', 'read'), ('contents', 'read')])
        self.assertRegex(self.TEXT, r'(?m)^concurrency:\n  group: rdy-core-release-advance\n'
                                    r'  cancel-in-progress: true$')

    def test_checkout_of_main_keeps_no_credential_and_the_run_is_the_pinned_script(self):
        self.assertRegex(self.TEXT, r'uses: actions/checkout@[0-9a-f]{40} # v\d')
        self.assertIn('          ref: main\n          persist-credentials: false\n          fetch-depth: 0\n',
                      self.TEXT)
        self.assertIn('run: /usr/bin/python3 -I -B scripts/ci/release_advance.py plan --summary '
                      '"$GITHUB_STEP_SUMMARY"', self.TEXT)
        env = re.search(r'(?m)^        env:\n((?:          .*\n)+)', self.TEXT).group(1)
        self.assertEqual(dict(re.findall(r'(?m)^          ([A-Z_]+): (.*)$', env)),
                         {'GITHUB_TOKEN': '${{ github.token }}', 'INPUT_VERSION': '${{ inputs.version }}',
                          'RDY_RELEASE_CONTROLLER_APP_ID': '${{ vars.RDY_RELEASE_CONTROLLER_APP_ID }}'})
        # the input is data in env, never part of the command line
        run_line = re.search(r'(?m)^        run: (.*)$', self.TEXT).group(1)
        self.assertNotIn('${{', run_line)

    def test_no_secret_app_environment_oidc_write_push_dispatch_or_release_command(self):
        for word in ('secrets', 'secret', 'create-github-app-token', 'environment', 'id-token', 'write', 'git push',
                     'git tag', 'gh ', 'workflow run', 'gh release', 'dispatches', 'curl', 'actions/github-script',
                     'contents: write', 'permission-', 'app-id', 'private-key', 'upload-artifact', 'token:'):
            with self.subTest(word=word):
                self.assertNotIn(word, self.CODE)
        self.assertEqual(re.findall(r'\$\{\{[^}]*\}\}', self.CODE),
                         ['${{ github.token }}', '${{ inputs.version }}', '${{ vars.RDY_RELEASE_CONTROLLER_APP_ID }}'])

    def test_the_script_has_no_write_path(self):
        source = code_of(SCRIPT.read_text())
        for word in ("'POST'", "'PUT'", "'PATCH'", "'DELETE'", 'method=', 'git push', "'push'", 'gh workflow',
                     'gh release', 'dispatches', 'git tag', 'git config', 'urlopen(', 'os.system', 'shell=True'):
            with self.subTest(word=word):
                if word == "'push'":
                    continue  # an event name; the next test pins the exact git commands
                self.assertNotIn(word, source)
        self.assertEqual(sorted(set(re.findall(r"\['git', '([a-z-]+)'", source))), ['rev-parse', 'show'])
        # no import beyond the standard library
        imports = set(re.findall(r'(?m)^import ([a-z_.]+)', source))
        self.assertLessEqual(imports, {'argparse', 'ast', 'hashlib', 'io', 'json', 'os', 're', 'subprocess', 'sys',
                                       'urllib.error', 'urllib.parse', 'urllib.request', 'zipfile'})
        self.assertNotRegex(source, r'(?m)^from ')

    def test_pinned_signer_and_release_files_are_untouched_by_the_advancer(self):
        for name in ('release.yml', 'release-evidence.yml', 'release-approval.yml'):
            self.assertIn(PIN, text_of(name))
        self.assertNotIn('release-advance', ''.join(text_of(n) for n in ('release.yml', 'release-evidence.yml',
                                                                          'release-approval.yml')))


if __name__ == '__main__':
    unittest.main()
