"""The release advancer: the stages, the plan, the candidate tag push and the workflow's shape.

Nothing here reaches the network or needs a `.git`. `decide` runs on fake facts; the readers take file text as a
string; the REST client and the push run on a fake transport. The trusted `eligibility.py` text is the fixture of
the `56f1c27d` SECURITY_WORKFLOWS block, and the workflow files are read from the working tree.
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


def text_of(name):
    return (WORKFLOWS / name).read_text()


def code_of(text):
    return re.sub(r'(?m)^\s*#.*$', '', text)



def trust():
    """The trusted facts at the fixture pin."""
    required, events = ra.read_security_policy(FIXTURE.read_text())
    return {'pin': PIN, 'required': required, 'events': events}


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
            'build': None, 'trust': t, 'security': empty_security(t), 'candidate_tag': False, 'candidate': None}
    base.update(over)
    return base


def at_gate(**over):
    return facts(rel_head=S, sha=S, **over)


GATE_OK = {'run_id': 11, 'attempt': 1, 'status': 'completed', 'conclusion': 'success'}
BUILD_OK = {'run_id': 12, 'attempt': 1, 'status': 'completed', 'conclusion': 'success'}
PUBLISH_JOB = 'Publish release'
CAND_RUNNING = {'run_id': 21, 'attempt': 2, 'status': 'in_progress', 'conclusion': None, 'artifact_id': None,
                'publish': {'status': 'in_progress', 'conclusion': None}}
CAND_OK = {'run_id': 21, 'attempt': 2, 'status': 'completed', 'conclusion': 'success', 'artifact_id': 31,
           'publish': {'status': 'completed', 'conclusion': 'success'}}


def at_build(**over):
    return at_gate(gate=GATE_OK, **over)


def at_security(**over):
    return at_build(**dict({'build': BUILD_OK}, **over))


def at_candidate(**over):
    f = at_security(**over)
    f['security'] = passing_security(f['trust'])
    return f


def at_publish(**over):
    return at_candidate(candidate_tag=True, candidate=CAND_OK, **over)


BUILDS = (facts, at_gate, at_build, at_security, at_candidate, at_publish)


def states(plan):
    return [(row['stage'], row['state']) for row in plan['stages']]


class StageTests(unittest.TestCase):
    def test_the_stages_are_exactly_the_seven_that_ship(self):
        self.assertEqual(ra.STAGES, ('published', 'rel', 'gate', 'build', 'security', 'candidate', 'publish'))
        self.assertEqual([stage for stage, _ in states(ra.decide(facts()))], list(ra.STAGES))
        self.assertEqual([stage for stage, _ in states(ra.decide(facts(release={'draft': False})))], list(ra.STAGES))

    def test_published_release_is_done_and_the_action_is_none(self):
        plan = ra.decide(facts(release={'draft': False}))
        self.assertEqual(plan['next_action'], {'kind': 'none', 'text': 'none'})
        self.assertEqual(states(plan)[0], ('published', 'done'))
        self.assertEqual({s for _, s in states(plan)[1:]}, {'skipped'})

    def test_a_draft_release_is_not_published(self):
        plan = ra.decide(facts(release={'draft': True}))
        self.assertEqual(states(plan)[:2], [('published', 'open'), ('rel', 'todo')])

    def test_missing_rel_branch_is_a_hand_step_at_main_head_never_a_push_action(self):
        plan = ra.decide(facts())
        self.assertEqual(plan['sha'], MAIN)
        self.assertEqual(plan['stages'][1]['stage'], 'rel')
        self.assertEqual(plan['stages'][1]['state'], 'todo')
        self.assertEqual(plan['next_action'], {'kind': 'hand', 'text': 'push rel/0.70.0 at ' + MAIN})
        self.assertEqual(states(plan)[2:],
                         [(n, 'pending') for n in ('gate', 'build', 'security', 'candidate', 'publish')])
        self.assertEqual(plan['holds'], [])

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
        self.assertEqual(states(plan)[2:5], [('gate', 'done'), ('build', 'wait'), ('security', 'pending')])

    def test_ap74_t1_the_tag_waits_for_the_build_run(self):
        ready = at_candidate()
        self.assertEqual(ra.decide(ready)['next_action']['kind'], 'push-candidate')
        for run in (None, dict(BUILD_OK, status='queued', conclusion=None),
                    dict(BUILD_OK, status='in_progress', conclusion=None)):
            with self.subTest(run=run):
                plan = ra.decide(dict(ready, build=run))
                self.assertEqual(plan['next_action'], {'kind': 'wait', 'text': 'wait'})
                self.assertEqual(states(plan)[2:5], [('gate', 'done'), ('build', 'wait'), ('security', 'pending')])
        for conclusion in ('failure', 'cancelled', 'timed_out', 'skipped'):
            with self.subTest(conclusion=conclusion):
                plan = ra.decide(dict(ready, build=dict(BUILD_OK, conclusion=conclusion)))
                reason = 'build run 12 concluded ' + conclusion
                self.assertEqual(plan['next_action'], {'kind': 'hold', 'text': 'hold: ' + reason})
                self.assertEqual(plan['holds'], [{'kind': 'build', 'reason': reason}])
                self.assertEqual(states(plan)[3], ('build', 'hold'))
        # read from GitHub: the newest push run of release-build.yml at S on rel/<V>, and no other run
        runs = '/actions/workflows/release-build.yml/runs'
        for rows, expected in (([], 'wait'), ([run_row(12, conclusion='failure')], 'hold'),
                               ([run_row(12, event='workflow_dispatch')], 'wait'),
                               ([run_row(12, head_sha='c' * 40)], 'wait'),
                               ([run_row(12, head_branch='main')], 'wait'),
                               ([run_row(12, conclusion='failure'), run_row(13)], 'push-candidate')):
            with self.subTest(rows=rows):
                table = dict(ready_table(), **{runs: (200, {'workflow_runs': rows})})
                transport = FakeTransport(table)
                f = ra.read_facts(ra.Api(transport, 'o/r'), checkout_show(), MAIN, '0.70.0')
                self.assertEqual(ra.decide(f)['next_action']['kind'], expected)
                query = [url for url, _ in transport.calls if runs in url]
                self.assertEqual(len(query), 1)
                for part in ('event=push', 'branch=rel%2F0.70.0', 'head_sha=' + S):
                    self.assertIn(part, query[0])
                # the tag is never pushed before that run passed
                if expected != 'push-candidate':
                    refused = FakeTransport(table)
                    with self.assertRaises(ra.Failure):
                        ra.push(ra.Api(refused, 'o/r'), ra.RefWriter(refused, 'o/r'), checkout_show(), MAIN,
                                '0.70.0', S)
                    self.assertEqual(refused.posts, [])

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
        self.assertEqual(states(plan)[4], ('security', 'hold'))

    def test_security_a_newer_failure_over_an_older_success_holds(self):
        # The reader keeps only the newest completed run, so [newer failure, older success] reaches `decide` as the
        # failure; the reader test below pins that choice. An older success never clears it.
        f, path = self.security_with(run_id=9, conclusion='failure', job_conclusion='failure')
        plan = ra.decide(f)
        self.assertEqual(states(plan)[4], ('security', 'hold'))
        self.assertEqual(plan['next_action']['kind'], 'hold')
        reason = plan['next_action']['text']
        self.assertIn(path, reason)
        self.assertIn('run 9', reason)
        self.assertTrue(any(h['kind'] == 'security' for h in plan['holds']))

    def test_security_a_newer_run_in_progress_over_an_older_success_waits(self):
        f, _ = self.security_with(newer_in_progress=True)
        plan = ra.decide(f)
        self.assertEqual(states(plan)[4], ('security', 'wait'))
        self.assertEqual(plan['next_action']['kind'], 'wait')

    def test_security_newest_success_with_a_failed_named_job_holds(self):
        for conclusion in ('failure', 'cancelled', 'skipped', None):
            with self.subTest(job_conclusion=conclusion):
                f, path = self.security_with(run_id=12, job_conclusion=conclusion)
                plan = ra.decide(f)
                self.assertEqual(states(plan)[4], ('security', 'hold'))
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
        self.assertEqual(states(plan)[4], ('security', 'hold'))
        self.assertIn(job, plan['next_action']['text'])
        self.assertIn('missing', plan['next_action']['text'])
        f['security'][path]['jobs'][job] = [{'status': 'completed', 'conclusion': 'success'}] * 2
        plan = ra.decide(f)
        self.assertEqual(states(plan)[4], ('security', 'hold'))
        self.assertIn('repeated', plan['next_action']['text'])
        del f['security'][path]['jobs'][job]
        self.assertEqual(states(ra.decide(f))[4], ('security', 'hold'))

    def test_security_a_hold_in_one_workflow_is_not_hidden_by_a_wait_in_another(self):
        f = at_security()
        f['security'] = passing_security(f['trust'])
        first, second = sorted(f['security'])[:2]
        f['security'][first] = security_run(f['trust'], first, conclusion='failure')
        f['security'][second] = no_security_run()
        self.assertEqual(states(ra.decide(f))[4], ('security', 'hold'))

    def test_security_every_required_job_passed_is_done(self):
        plan = ra.decide(at_candidate())
        self.assertEqual(states(plan)[4], ('security', 'done'))

    def test_missing_candidate_tag_is_the_push_candidate_action_at_s(self):
        plan = ra.decide(at_candidate())
        self.assertEqual(states(plan)[4:], [('security', 'done'), ('candidate', 'todo'), ('publish', 'pending')])
        self.assertEqual(plan['next_action'], {'kind': 'push-candidate', 'text': 'push candidate/v0.70.0 at ' + S})
        self.assertEqual((plan['version'], plan['sha']), ('0.70.0', S))
        self.assertEqual(plan['holds'], [])

    def test_the_candidate_push_waits_for_the_gate_and_the_security_stage(self):
        for build in (facts, at_gate, at_security):
            with self.subTest(build=build.__name__):
                self.assertNotEqual(ra.decide(build())['next_action']['kind'], 'push-candidate')
        f, _ = self.security_with(conclusion='failure', job_conclusion='failure')
        self.assertEqual(ra.decide(f)['next_action']['kind'], 'hold')

    def test_a_candidate_tag_with_no_run_yet_waits(self):
        plan = ra.decide(at_candidate(candidate_tag=True, candidate=None))
        self.assertEqual(plan['next_action'], {'kind': 'wait', 'text': 'wait'})
        self.assertEqual(states(plan)[5:], [('candidate', 'wait'), ('publish', 'pending')])

    def test_a_running_candidate_run_makes_publish_wait_on_its_publish_job(self):
        plan = ra.decide(at_candidate(candidate_tag=True, candidate=CAND_RUNNING))
        self.assertEqual(plan['next_action'], {'kind': 'wait', 'text': 'wait'})
        self.assertEqual(states(plan)[5:], [('candidate', 'done'), ('publish', 'wait')])
        self.assertIn('run 21', plan['stages'][6]['detail'])
        self.assertIn('Publish release', plan['stages'][6]['detail'])
        self.assertIn('in_progress', plan['stages'][6]['detail'])
        self.assertEqual(plan['stages'][6]['record'], {'run_id': 21})

    def test_a_publish_job_not_yet_listed_is_not_started_and_waits(self):
        plan = ra.decide(at_candidate(candidate_tag=True, candidate=dict(CAND_RUNNING, publish=None)))
        self.assertEqual((plan['next_action']['kind'], states(plan)[6]), ('wait', ('publish', 'wait')))
        self.assertIn('not started', plan['stages'][6]['detail'])

    def test_a_successful_candidate_run_still_waits_on_its_publish_job_until_the_release_is_published(self):
        plan = ra.decide(at_publish())
        self.assertEqual(plan['next_action'], {'kind': 'wait', 'text': 'wait'})
        self.assertEqual(plan['stages'][5]['state'], 'done')
        self.assertEqual(plan['stages'][5]['record'], {'run_id': 21, 'attempt': 2, 'artifact_id': 31})
        self.assertEqual(states(plan)[6], ('publish', 'wait'))
        self.assertIn('concluded success', plan['stages'][6]['detail'])
        # a draft is not published
        self.assertEqual(ra.decide(at_publish(release={'draft': True}))['next_action']['kind'], 'wait')

    def test_a_failed_candidate_run_is_a_hold_that_names_the_run(self):
        for conclusion in ('failure', 'cancelled', 'timed_out', 'skipped'):
            with self.subTest(conclusion=conclusion):
                plan = ra.decide(at_candidate(candidate_tag=True, candidate=dict(CAND_OK, conclusion=conclusion)))
                self.assertEqual(plan['next_action']['kind'], 'hold')
                self.assertIn('candidate run 21 concluded ' + conclusion, plan['next_action']['text'])
                self.assertEqual(states(plan)[5:], [('candidate', 'hold'), ('publish', 'pending')])
                self.assertTrue(any(h['kind'] == 'candidate' and 'run 21' in h['reason'] for h in plan['holds']))

    def test_a_publish_job_that_ended_without_success_is_a_hold_that_names_the_run(self):
        job = {'status': 'completed', 'conclusion': 'failure'}
        plan = ra.decide(at_candidate(candidate_tag=True, candidate=dict(CAND_OK, publish=job)))
        self.assertEqual((plan['next_action']['kind'], states(plan)[6]), ('hold', ('publish', 'hold')))
        self.assertIn('run 21', plan['next_action']['text'])
        self.assertIn('Publish release', plan['next_action']['text'])

    def test_candidate_with_a_missing_artifact_holds_and_never_writes(self):
        plan = ra.decide(at_candidate(candidate_tag=True, candidate=dict(CAND_OK, artifact_id=None)))
        self.assertEqual((plan['next_action']['kind'], states(plan)[5]), ('hold', ('candidate', 'hold')))
        reason = ('the candidate artifact rdy-candidate-a2 of run 21 is missing or expired; '
                  'a fresh candidate run is needed')
        self.assertEqual(plan['next_action']['text'], 'hold: ' + reason)
        self.assertIn({'kind': 'candidate', 'reason': reason}, plan['holds'])
        self.assertEqual(states(plan)[6:], [('publish', 'pending')])

    def test_a_published_release_is_done_whatever_the_candidate_run_says(self):
        for run in (None, CAND_RUNNING, dict(CAND_OK, conclusion='failure')):
            with self.subTest(run=run):
                plan = ra.decide(at_candidate(candidate_tag=True, candidate=run, release={'draft': False}))
                self.assertEqual(plan['next_action'], {'kind': 'none', 'text': 'none'})

    def test_the_plan_names_no_frozen_workflow_dispatch_attestation_app_or_qualification(self):
        for build in BUILDS:
            for extra in ({}, {'release': {'draft': False}}):
                plan = ra.decide(build(**extra))
                text = json.dumps(plan) + ra.render_summary(plan)
                with self.subTest(build=build.__name__, extra=bool(extra)):
                    self.assertEqual(set(plan), {'version', 'sha', 'stages', 'next_action', 'holds'})
                    for word in ('release-evidence', 'release.yml', 'release-approval', 'dispatch', 'attestation',
                                 'App', 'qualification', 'trusted', 'evidence'):
                        self.assertNotIn(word, text)

    def test_decide_is_pure(self):
        f = at_publish()
        before = copy.deepcopy(f)
        with mock.patch('subprocess.run', side_effect=AssertionError('no process')), \
                mock.patch('urllib.request.OpenerDirector.open', side_effect=AssertionError('no network')):
            first, second = ra.decide(f), ra.decide(f)
        self.assertEqual(f, before)
        self.assertEqual(first, second)
        json.dumps(first)

    def test_a_write_action_is_only_ever_the_candidate_tag_after_gate_and_security_pass(self):
        for build in BUILDS:
            plan = ra.decide(build())
            with self.subTest(build=build.__name__):
                if plan['next_action']['kind'] == 'push-candidate':
                    self.assertEqual(states(plan)[2:5], [('gate', 'done'), ('build', 'done'), ('security', 'done')])
                    self.assertFalse(build().get('candidate_tag'))
                self.assertIn(plan['next_action']['kind'], ('none', 'hand', 'wait', 'hold', 'push-candidate'))


class TrustedPinTests(unittest.TestCase):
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


class ReaderTests(unittest.TestCase):
    def test_workspace_version(self):
        self.assertRegex(ra.workspace_version((ROOT / 'Cargo.toml').read_text()), r'^0\.\d+\.0$')
        self.assertEqual(ra.workspace_version('[package]\nversion = "9.9.9"\n[workspace.package]\n'
                                              'edition = "2024"\nversion = "0.5.0"\n[dependencies]\nversion = "1"\n'),
                         '0.5.0')
        with self.assertRaises(ra.Failure):
            ra.workspace_version('[package]\nversion = "1.0.0"\n')


class FakeTransport:
    """A transport that answers GETs from a table of path -> (status, JSON) and records every request. A POST is
    recorded and answered with `post_status`; a 201 creates the ref it names, as GitHub does."""

    def __init__(self, table, blobs=None, post_status=201, readback=None):
        self.table, self.blobs, self.calls = table, blobs or {}, []
        self.posts, self.post_status, self.readback = [], post_status, readback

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

    def post(self, url, payload, limit):
        self.posts.append((url, payload))
        if self.post_status == 201:
            path = '/git/ref/' + payload['ref'][len('refs/'):]
            self.table[path] = (200, {'object': {'sha': self.readback or payload['sha']}})
        return self.post_status, {}, b'{}'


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
    def read(self, table, blobs=None, version='0.70.0', main_head=MAIN):
        transport = FakeTransport(table, blobs)
        api = ra.Api(transport, 'o/r')
        return ra.read_facts(api, checkout_show(), main_head, version), transport

    def test_start_of_a_release_reads_main_and_makes_only_gets(self):
        f, transport = self.read({})
        self.assertEqual((f['version'], f['sha'], f['rel_head'], f['gate'], f['candidate_tag']),
                         ('0.70.0', MAIN, None, None, False))
        self.assertEqual(f['trust']['pin'], PIN)
        self.assertEqual(f['trust']['required'][GATE_JOB], GATE_PATH)
        self.assertNotIn(FAST, f['trust']['required'])
        self.assertEqual(set(f), {'version', 'main_head', 'sha', 'release', 'rel_head', 'gate', 'build', 'trust',
                                  'security', 'candidate_tag', 'candidate'})
        self.assertTrue(transport.calls)
        self.assertEqual(transport.posts, [])
        plan = ra.decide(f)
        self.assertEqual(plan['next_action'], {'kind': 'hand', 'text': 'push rel/0.70.0 at ' + MAIN})
        self.assertEqual(plan['holds'], [])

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
            '/actions/workflows/release-build.yml/runs': (200, {'workflow_runs': [run_row(6)]}),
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
            '/actions/runs/80/jobs': (200, {'jobs': [
                {'name': 'Fast', 'status': 'completed', 'conclusion': 'success'},
                {'name': PUBLISH_JOB, 'status': 'completed', 'conclusion': 'success'}]}),
        }
        f, transport = self.read(table)
        self.assertEqual((f['sha'], f['rel_head']), (S, S))
        self.assertEqual(f['gate']['run_id'], 5)
        self.assertEqual(f['build'], {'run_id': 6, 'attempt': 1, 'status': 'completed', 'conclusion': 'success'})
        self.assertEqual(f['candidate'], {'run_id': 80, 'attempt': 2, 'status': 'completed',
                                          'conclusion': 'success', 'artifact_id': 802,
                                          'publish': {'status': 'completed', 'conclusion': 'success'}})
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
        self.assertTrue(all(url.startswith(ra.API + '/repos/o/r/') for url, _ in transport.calls))
        self.assertTrue(all(authenticated for _, authenticated in transport.calls))
        # nothing of the frozen chain is read
        self.assertFalse([url for url, _ in transport.calls
                          if any(word in url for word in ('release-evidence', 'release.yml', 'attestation'))])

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
        self.assertEqual(states(plan)[4], ('security', 'hold'))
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
        self.assertEqual(states(ra.decide(at_security(security=others)))[4], ('security', 'wait'))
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

    def candidate_table(self, run=None, jobs=None, artifacts=None, status='completed', conclusion='success'):
        run = run or run_row(80, run_attempt=2, head_branch='candidate/v0.70.0', status=status, conclusion=conclusion)
        return {'/git/ref/heads/rel/0.70.0': (200, {'object': {'sha': S}}),
                '/git/ref/tags/candidate/v0.70.0': (200, {'object': {'sha': S}}),
                '/actions/workflows/release-candidate.yml/runs': (200, {'workflow_runs': [run]}),
                '/actions/runs/80/artifacts': (200, {'artifacts': artifacts or []}),
                '/actions/runs/80/jobs': (200, {'jobs': jobs if jobs is not None else []})}

    def test_a_running_candidate_run_reads_its_publish_job_and_no_artifact(self):
        jobs = [{'name': PUBLISH_JOB, 'status': 'queued', 'conclusion': None},
                {'name': 'Sign', 'status': 'in_progress', 'conclusion': None}]
        f, transport = self.read(self.candidate_table(jobs=jobs, status='in_progress', conclusion=None))
        self.assertEqual(f['candidate'], {'run_id': 80, 'attempt': 2, 'status': 'in_progress', 'conclusion': None,
                                          'artifact_id': None, 'publish': {'status': 'queued', 'conclusion': None}})
        self.assertFalse([url for url, _ in transport.calls if '/artifacts' in url])

    def test_a_candidate_run_without_a_listed_publish_job_has_none(self):
        f, _ = self.read(self.candidate_table(jobs=[{'name': 'Sign', 'status': 'completed', 'conclusion': 'success'}],
                                              status='in_progress', conclusion=None))
        self.assertIsNone(f['candidate']['publish'])
        jobs = [{'name': PUBLISH_JOB, 'status': 'completed', 'conclusion': 'success'}] * 2
        f, _ = self.read(self.candidate_table(jobs=jobs, status='in_progress', conclusion=None))
        self.assertIsNone(f['candidate']['publish'])

    def test_a_failed_candidate_run_is_a_hold_from_rest_facts(self):
        f, _ = self.read(dict(ready_table(tag=True), **self.candidate_table(conclusion='failure')))
        plan = ra.decide(f)
        self.assertEqual(plan['next_action']['kind'], 'hold')
        self.assertIn('candidate run 80 concluded failure', plan['next_action']['text'])

    def test_an_unreadable_candidate_job_list_is_a_failed_read(self):
        table = self.candidate_table(status='in_progress', conclusion=None)
        table['/actions/runs/80/jobs'] = (500, {})
        with self.assertRaises(ra.Failure):
            self.read(table)

    def test_a_published_release_is_read_as_published(self):
        f, _ = self.read({'/releases/tags/v0.70.0': (200, {'tag_name': 'v0.70.0', 'draft': False})})
        self.assertEqual(ra.decide(f)['next_action'], {'kind': 'none', 'text': 'none'})

    def test_candidate_artifact_missing_or_expired_is_a_fact_not_a_failure(self):
        for artifacts in ([], [{'id': 801, 'name': 'rdy-candidate-a1', 'expired': False}],
                          [{'id': 802, 'name': 'rdy-candidate-a2', 'expired': True}]):
            with self.subTest(artifacts=artifacts):
                f, _ = self.read(self.candidate_table(artifacts=artifacts))
                self.assertEqual(f['candidate'], {'run_id': 80, 'attempt': 2, 'status': 'completed',
                                                  'conclusion': 'success', 'artifact_id': None, 'publish': None})
                plan = ra.decide(dict(f, gate=GATE_OK, build=BUILD_OK, trust=trust(), security=passing_security(trust())))
                self.assertEqual(states(plan)[5], ('candidate', 'hold'))
                self.assertIn('the candidate artifact rdy-candidate-a2 of run 80 is missing or expired; '
                              'a fresh candidate run is needed', plan['next_action']['text'])

    def test_other_failed_artifact_reads_still_fail(self):
        base = self.candidate_table()
        with self.assertRaises(ra.Failure):
            self.read(dict(base, **{'/actions/runs/80/artifacts': (500, {})}))
        with self.assertRaises(ra.Failure):
            self.read(dict(base, **{'/actions/runs/80/artifacts': (200, {'artifacts': 'x'})}))
        twice = [{'id': 1, 'name': 'rdy-candidate-a2', 'expired': False},
                 {'id': 2, 'name': 'rdy-candidate-a2', 'expired': False}]
        with self.assertRaises(ra.Failure):
            self.read(dict(base, **{'/actions/runs/80/artifacts': (200, {'artifacts': twice})}))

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
            ra.read_facts(api, show, MAIN, '0.70.0')

    def test_the_reading_client_has_no_write_method(self):
        names = {n for n in dir(ra.Api) if not n.startswith('_')}
        self.assertFalse({'post', 'put', 'patch', 'delete', 'request', 'dispatch', 'create', 'push'} & names)


def ready_table(tag=False):
    """REST answers for a release whose gate and security stages passed at S, with or without the candidate tag."""
    every = [{'name': n, 'status': 'completed', 'conclusion': 'success'} for n in trust()['required']]
    table = {'/git/ref/heads/rel/0.70.0': (200, {'object': {'sha': S}}),
             '/actions/workflows/gate.yml/runs': (200, {'workflow_runs': [run_row(11)]}),
             '/actions/workflows/release-build.yml/runs': (200, {'workflow_runs': [run_row(12)]}),
             '/actions/workflows/ci.yml/runs': (200, {'workflow_runs': [run_row(90)]}),
             '/actions/workflows/security.yml/runs': (200, {'workflow_runs': [run_row(91)]})}
    for run in (11, 90, 91):
        table['/actions/runs/%d/jobs' % run] = (200, {'jobs': every})
    if tag:
        table['/git/ref/tags/candidate/v0.70.0'] = (200, {'object': {'sha': S}})
    return table


TOKEN = 'tk-fake-1'
REF = 'refs/tags/candidate/v0.70.0'


class MainTests(unittest.TestCase):
    def run_main(self, env, argv=('plan',), table=None, transport=None):
        out, err = io.StringIO(), io.StringIO()
        transport = transport or FakeTransport({} if table is None else table)
        with mock.patch.object(ra, 'git_head', return_value=MAIN), mock.patch.object(ra, 'git_show', checkout_show()), \
                mock.patch.object(ra, 'Transport', lambda token: transport), \
                mock.patch.object(ra, 'REPOSITORY', 'o/r'), \
                mock.patch('sys.stdout', out), mock.patch('sys.stderr', err):
            code = ra.main(list(argv), env)
        return code, out.getvalue(), err.getvalue(), transport

    def test_a_failed_read_exits_1_with_the_reason_and_prints_no_plan(self):
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(ra, 'git_head', return_value=MAIN), \
                mock.patch.object(ra.Api, '_json', side_effect=ra.Failure('GET /x answered 500')), \
                mock.patch('sys.stdout', out), mock.patch('sys.stderr', err):
            code = ra.main(['plan'], {'GITHUB_TOKEN': 't', 'INPUT_VERSION': '0.70.0'})
        self.assertEqual((code, out.getvalue()), (1, ''))
        self.assertEqual(err.getvalue(), 'release advance: GET /x answered 500\n')

    def test_no_token_exits_1(self):
        for argv, env in ((('plan',), {}), (('push',), {'PUSH_VERSION': '0.70.0', 'PUSH_SHA': S})):
            with self.subTest(argv=argv):
                code, out, err, transport = self.run_main(env, argv)
                self.assertEqual((code, out), (1, ''))
                self.assertTrue(err.startswith('release advance: '))
                self.assertEqual(transport.posts, [])

    def test_a_candidate_with_a_missing_artifact_exits_0_with_a_hold_and_no_write(self):
        table = ready_table(tag=True)
        table['/actions/workflows/release-candidate.yml/runs'] = (200, {'workflow_runs': [
            run_row(80, run_attempt=2, head_branch='candidate/v0.70.0')]})
        table['/actions/runs/80/artifacts'] = (200, {'artifacts': []})
        table['/actions/runs/80/jobs'] = (200, {'jobs': []})
        code, out, err, transport = self.run_main({'GITHUB_TOKEN': 't', 'INPUT_VERSION': '0.70.0'}, table=table)
        self.assertEqual((code, err), (0, ''))
        plan = json.loads(out)
        self.assertEqual([(r['stage'], r['state']) for r in plan['stages']][2:],
                         [('gate', 'done'), ('build', 'done'), ('security', 'done'), ('candidate', 'hold'), ('publish', 'pending')])
        self.assertEqual(plan['next_action']['kind'], 'hold')
        self.assertEqual(transport.posts, [])
        self.assertTrue(all(url.startswith(ra.API + '/repos/o/r/') for url, _ in transport.calls))

    def test_a_running_candidate_run_exits_0_and_publish_waits(self):
        table = ready_table(tag=True)
        table['/actions/workflows/release-candidate.yml/runs'] = (200, {'workflow_runs': [
            run_row(80, status='in_progress', conclusion=None, head_branch='candidate/v0.70.0')]})
        table['/actions/runs/80/jobs'] = (200, {'jobs': [
            {'name': PUBLISH_JOB, 'status': 'in_progress', 'conclusion': None}]})
        code, out, err, transport = self.run_main({'GITHUB_TOKEN': 't', 'INPUT_VERSION': '0.70.0'}, table=table)
        self.assertEqual((code, err), (0, ''))
        plan = json.loads(out)
        self.assertEqual(plan['next_action'], {'kind': 'wait', 'text': 'wait'})
        self.assertEqual([(r['stage'], r['state']) for r in plan['stages']][5:],
                         [('candidate', 'done'), ('publish', 'wait')])
        self.assertEqual(transport.posts, [])

    def test_a_plan_exits_0_with_one_json_object_and_a_summary(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            summary = Path(tmp) / 'summary.md'
            code, out, err, transport = self.run_main({'GITHUB_TOKEN': 't', 'INPUT_VERSION': '0.70.0'},
                                                      ('plan', '--summary', str(summary)))
            text = summary.read_text()
        self.assertEqual((code, err), (0, ''))
        plan = json.loads(out)
        self.assertEqual((plan['version'], plan['sha']), ('0.70.0', MAIN))
        self.assertEqual(plan['next_action'], {'kind': 'hand', 'text': 'push rel/0.70.0 at ' + MAIN})
        self.assertIn('| rel | todo |', text)
        self.assertIn('Next action: `push rel/0.70.0 at ' + MAIN + '`', text)
        self.assertNotIn(FAST, text)
        self.assertEqual(transport.posts, [])

    def test_github_output_has_exactly_action_version_and_sha(self):
        import tempfile
        cases = ((None, 'action=hand\nversion=0.70.0\nsha=' + MAIN + '\n'),
                 (ready_table(), 'action=push-candidate\nversion=0.70.0\nsha=' + S + '\n'),
                 (ready_table(tag=True), 'action=wait\nversion=0.70.0\nsha=' + S + '\n'))
        for table, expected in cases:
            with self.subTest(expected=expected), tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp) / 'output'
                path.write_text('earlier=1\n')
                code, _, err, transport = self.run_main({'GITHUB_TOKEN': 't', 'INPUT_VERSION': '0.70.0'},
                                                        ('plan', '--github-output', str(path)), table=table)
                self.assertEqual((code, err), (0, ''))
                self.assertEqual(path.read_text(), 'earlier=1\n' + expected)
                self.assertEqual(transport.posts, [])

    def test_github_output_of_a_hold_and_of_a_published_release(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'output'
            table = {'/releases/tags/v0.70.0': (200, {'tag_name': 'v0.70.0', 'draft': False})}
            self.run_main({'GITHUB_TOKEN': 't', 'INPUT_VERSION': '0.70.0'}, ('plan', '--github-output', str(path)),
                          table=table)
            self.assertEqual(path.read_text(), 'action=none\nversion=0.70.0\nsha=' + MAIN + '\n')
            path.unlink()
            table = dict(ready_table(), **{'/actions/workflows/gate.yml/runs': (200, {'workflow_runs': [
                run_row(11, conclusion='failure')]})})
            self.run_main({'GITHUB_TOKEN': 't', 'INPUT_VERSION': '0.70.0'}, ('plan', '--github-output', str(path)),
                          table=table)
            self.assertEqual(path.read_text(), 'action=hold\nversion=0.70.0\nsha=' + S + '\n')

    def test_a_failed_read_writes_no_github_output(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'output'
            code, out, _, _ = self.run_main({'GITHUB_TOKEN': 't', 'INPUT_VERSION': '0.70.0'},
                                            ('plan', '--github-output', str(path)),
                                            table={'/git/ref/heads/rel/0.70.0': (500, {})})
            self.assertEqual((code, out, path.exists()), (1, '', False))


class PushTests(unittest.TestCase):
    """The one write of the advancer: a ref create for refs/tags/candidate/v<V> at S, read back."""

    def push(self, table, version='0.70.0', sha=S, **transport_args):
        transport = FakeTransport(table, **transport_args)
        api = ra.Api(transport, 'o/r')
        try:
            result = ra.push(api, ra.RefWriter(transport, 'o/r'), checkout_show(), MAIN, version, sha)
        except ra.Failure as err:
            return err, transport
        return result, transport

    def test_the_push_makes_exactly_one_ref_create_and_reads_it_back(self):
        result, transport = self.push(ready_table())
        self.assertEqual(result, 'pushed ' + REF + ' at ' + S)
        self.assertEqual(transport.posts, [(ra.API + '/repos/o/r/git/refs', {'ref': REF, 'sha': S})])
        readback = transport.calls[-1][0]
        self.assertEqual(readback, ra.API + '/repos/o/r/git/ref/tags/candidate/v0.70.0')

    def test_the_facts_are_read_again_before_the_write(self):
        _, transport = self.push(ready_table())
        self.assertTrue(any('/actions/workflows/gate.yml/runs' in url for url, _ in transport.calls[:-1]))
        self.assertTrue(any(url.endswith('/git/ref/tags/candidate/v0.70.0') for url, _ in transport.calls[:-1]))

    def test_an_existing_candidate_tag_refuses_with_no_write(self):
        result, transport = self.push(ready_table(tag=True))
        self.assertIsInstance(result, ra.Failure)
        self.assertIn('push-candidate', str(result))
        self.assertEqual(transport.posts, [])

    def test_a_422_refuses_and_is_never_retried(self):
        result, transport = self.push(ready_table(), post_status=422)
        self.assertIsInstance(result, ra.Failure)
        self.assertIn('422', str(result))
        self.assertEqual(len(transport.posts), 1)

    def test_any_other_answer_is_a_failure_with_one_write(self):
        for status in (200, 401, 403, 404, 409, 500):
            with self.subTest(status=status):
                result, transport = self.push(ready_table(), post_status=status)
                self.assertIsInstance(result, ra.Failure)
                self.assertEqual(len(transport.posts), 1)

    def test_a_readback_that_is_not_s_is_a_failure(self):
        result, transport = self.push(ready_table(), readback='c' * 40)
        self.assertIsInstance(result, ra.Failure)
        self.assertIn('read back', str(result))
        self.assertEqual(len(transport.posts), 1)

    def test_a_plan_that_is_not_push_candidate_refuses_with_no_write(self):
        cases = {'no rel branch': {}, 'gate failed': dict(ready_table(), **{
            '/actions/workflows/gate.yml/runs': (200, {'workflow_runs': [run_row(11, conclusion='failure')]})}),
                 'gate not started': dict(ready_table(), **{'/actions/workflows/gate.yml/runs': (200, {
                     'workflow_runs': []})}),
                 'published': dict(ready_table(), **{'/releases/tags/v0.70.0': (200, {'tag_name': 'v0.70.0',
                                                                                          'draft': False})})}
        cases['no rel branch'] = {k: v for k, v in ready_table().items() if 'heads/rel' not in k}
        for name, table in cases.items():
            with self.subTest(case=name):
                result, transport = self.push(table)
                self.assertIsInstance(result, ra.Failure)
                self.assertEqual(transport.posts, [])

    def test_a_plan_for_another_version_or_sha_refuses_with_no_write(self):
        for version, sha in (('0.70.0', 'd' * 40), ('0.70.0', MAIN), ('0.71.0', S)):
            with self.subTest(version=version, sha=sha):
                result, transport = self.push(ready_table(), version=version, sha=sha)
                self.assertIsInstance(result, ra.Failure)
                self.assertEqual(transport.posts, [])

    def test_the_command_reads_token_version_and_sha_from_env_and_prints_one_line(self):
        env = {'GH_TOKEN': TOKEN, 'PUSH_VERSION': '0.70.0', 'PUSH_SHA': S}
        code, out, err, transport = MainTests.run_main(self, env, ('push',), table=ready_table())
        self.assertEqual((code, err), (0, ''))
        self.assertEqual(out, 'pushed ' + REF + ' at ' + S + '\n')
        self.assertEqual(len(transport.posts), 1)
        self.assertNotIn(TOKEN, out + err)

    def test_the_command_refuses_a_malformed_version_or_sha_before_any_read(self):
        for version, sha in (('0.70', S), ('v0.70.0', S), ('0.70.0', S[:39]), ('0.70.0', S.upper()), ('', S),
                             ('0.70.0', ''), ('../x', S)):
            with self.subTest(version=version, sha=sha):
                env = {'GH_TOKEN': TOKEN, 'PUSH_VERSION': version, 'PUSH_SHA': sha}
                code, out, err, transport = MainTests.run_main(self, env, ('push',), table=ready_table())
                self.assertEqual((code, out), (1, ''))
                self.assertTrue(err.startswith('release advance: '))
                self.assertEqual((transport.posts, transport.calls), ([], []))

    def test_the_command_exits_1_on_a_refusal_and_never_prints_the_token(self):
        env = {'GH_TOKEN': TOKEN, 'PUSH_VERSION': '0.70.0', 'PUSH_SHA': S}
        for table, post_status in ((ready_table(tag=True), 201), (ready_table(), 422)):
            with self.subTest(post_status=post_status):
                transport = FakeTransport(table, post_status=post_status)
                code, out, err, _ = MainTests.run_main(self, env, ('push',), transport=transport)
                self.assertEqual((code, out), (1, ''))
                self.assertTrue(err.startswith('release advance: '))
                self.assertNotIn(TOKEN, err)
                self.assertLessEqual(len(transport.posts), 1)

    def test_the_plan_command_never_writes_even_with_a_push_candidate_plan(self):
        code, out, _, transport = MainTests.run_main(self, {'GITHUB_TOKEN': 't', 'INPUT_VERSION': '0.70.0'},
                                                     ('plan',), table=ready_table())
        self.assertEqual(code, 0)
        self.assertEqual(json.loads(out)['next_action']['kind'], 'push-candidate')
        self.assertEqual(transport.posts, [])

    def test_the_transport_posts_json_with_the_bearer_token_and_does_not_follow_a_redirect(self):
        seen = {}

        class Answer:
            status = 201
            headers = {}

            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return False

            def read(self, limit):
                return b'{}'

        def opener_open(opener, request, timeout=None):
            seen.update(url=request.full_url, method=request.get_method(), data=request.data, timeout=timeout,
                        auth=request.get_header('Authorization'), kind=request.get_header('Content-type'),
                        handlers=[type(h).__name__ for h in opener.handlers])
            return Answer()

        with mock.patch('urllib.request.OpenerDirector.open', opener_open):
            status, _, body = ra.Transport(TOKEN).post(ra.API + '/repos/o/r/git/refs', {'ref': REF, 'sha': S}, 100)
        self.assertEqual((status, body), (201, b'{}'))
        self.assertEqual((seen['method'], seen['url']), ('POST', ra.API + '/repos/o/r/git/refs'))
        self.assertEqual(json.loads(seen['data']), {'ref': REF, 'sha': S})
        self.assertEqual(seen['auth'], 'Bearer ' + TOKEN)
        self.assertEqual(seen['kind'], 'application/json')
        self.assertEqual(seen['timeout'], ra.REQUEST_DEADLINE)
        self.assertIn('_NoRedirect', seen['handlers'])


class WorkflowPolicyTests(unittest.TestCase):
    TEXT = text_of('release-advance.yml')
    CODE = code_of(TEXT)
    PIN_ACTION = 'actions/create-github-app-token@fee1f7d63c2ff003460e3d139729b119787bc349'

    def job(self, name):
        found = re.search(r'(?ms)^  ' + name + r':\n(.*?)(?=^  [A-Za-z0-9_-]+:\n|\Z)', self.CODE)
        self.assertIsNotNone(found, name)
        return found.group(1)

    def test_triggers_are_schedule_and_dispatch_with_one_optional_version_input(self):
        on = re.search(r'(?m)^on:\n((?:  .*\n|\s*\n)+)', self.TEXT).group(1)
        self.assertEqual(re.findall(r'(?m)^  ([a-z_]+):', on), ['schedule', 'workflow_dispatch'])
        self.assertIn('- cron: "*/30 * * * *"', on)
        self.assertEqual(re.findall(r'(?m)^      ([a-z_]+):\n        description', on), ['version'])
        self.assertRegex(on, r'version:\n        description: .*\n        type: string\n        required: false')
        for word in ('pull_request', 'push:', 'workflow_run', 'workflow_call', 'repository_dispatch'):
            self.assertNotIn(word, on)

    def test_two_jobs_no_workflow_permission_and_the_concurrency_group_stays(self):
        self.assertRegex(self.TEXT, r'(?m)^permissions: \{\}$')
        self.assertEqual(re.findall(r'(?m)^  ([A-Za-z0-9_-]+):\n    name:', self.TEXT), ['advance', 'push'])
        self.assertRegex(self.TEXT, r'(?m)^concurrency:\n  group: rdy-core-release-advance\n'
                                    r'  cancel-in-progress: true$')

    def test_the_advance_job_stays_read_only_with_no_environment_and_gains_three_outputs(self):
        job = self.job('advance')
        self.assertIn('    runs-on: ubuntu-24.04\n    timeout-minutes: 10\n    permissions:\n      actions: read\n'
                      '      contents: read\n', job)
        self.assertEqual(re.findall(r'(?m)^\s+([a-z-]+): (read|write|none)$', job),
                         [('actions', 'read'), ('contents', 'read')])
        for word in ('environment', 'secrets', 'id-token', 'create-github-app-token', 'write'):
            self.assertNotIn(word, job)
        self.assertIn('    outputs:\n      action: ${{ steps.plan.outputs.action }}\n'
                      '      version: ${{ steps.plan.outputs.version }}\n'
                      '      sha: ${{ steps.plan.outputs.sha }}\n', job)
        self.assertRegex(job, r'(?m)^      - name: Plan the next release step\n        id: plan\n')

    def test_checkout_of_main_keeps_no_credential_and_the_plan_run_is_the_pinned_script(self):
        job = self.job('advance')
        self.assertRegex(job, r'uses: actions/checkout@[0-9a-f]{40} # v\d')
        self.assertIn('          ref: main\n          persist-credentials: false\n          fetch-depth: 0\n', job)
        self.assertIn('run: /usr/bin/python3 -I -B scripts/ci/release_advance.py plan --summary '
                      '"$GITHUB_STEP_SUMMARY" --github-output "$GITHUB_OUTPUT"', job)
        env = re.search(r'(?m)^        env:\n((?:          .*\n)+)', job).group(1)
        self.assertEqual(dict(re.findall(r'(?m)^          ([A-Z_]+): (.*)$', env)),
                         {'GITHUB_TOKEN': '${{ github.token }}', 'INPUT_VERSION': '${{ inputs.version }}'})
        # the input is data in env, never part of the command line
        run_line = re.search(r'(?m)^        run: (.*)$', job).group(1)
        self.assertNotIn('${{', run_line)

    def test_the_push_job_runs_only_for_push_candidate_in_the_controller_environment(self):
        job = self.job('push')
        self.assertTrue(job.startswith('    name: Push the candidate tag\n    needs: advance\n'
                                       "    if: needs.advance.outputs.action == 'push-candidate'\n"), job[:200])
        self.assertIn('    environment: release-controller\n', job)
        self.assertIn('    permissions:\n      contents: read\n', job)
        self.assertEqual(re.search(r'(?m)^    permissions:\n((?:      .*\n)+)', job).group(1), '      contents: read\n')
        self.assertRegex(job, r'(?m)^    timeout-minutes: \d+$')
        self.assertIn('    runs-on: ubuntu-24.04\n', job)
        self.assertNotIn('id-token', job)

    def test_the_push_job_decides_on_the_key_without_printing_it(self):
        job = self.job('push')
        first = re.search(r'(?ms)^    steps:\n(      - .*?)(?=^      - )', job).group(1)
        self.assertIn('        id: key\n', first)
        self.assertIn('          KEY: ${{ secrets.RDY_RELEASE_CONTROLLER_APP_PRIVATE_KEY }}\n', first)
        self.assertRegex(first, r'\[ -n "\$KEY" \]')
        self.assertIn('present=true', first)
        self.assertIn('present=false', first)
        self.assertEqual(len(re.findall(r'\$\{?KEY\b', first)), 1)
        for word in ('echo "$KEY"', "echo $KEY", 'printf', 'cat', 'env\n', 'set -x', 'add-mask'):
            self.assertNotIn(word, first)

    def test_without_the_key_one_step_prints_the_dry_run_line_and_the_job_succeeds(self):
        job = self.job('push')
        dry = re.search(r'(?ms)^      - name: ([^\n]*)\n        if: steps\.key\.outputs\.present != \'true\'\n(.*?)'
                        r'(?=^      - |\Z)', job)
        self.assertIsNotNone(dry)
        body = dry.group(2)
        self.assertIn('run: \'echo "key absent: would push candidate/v$VERSION at $SHA"\'', body)
        self.assertIn('          VERSION: ${{ needs.advance.outputs.version }}\n', body)
        self.assertIn('          SHA: ${{ needs.advance.outputs.sha }}\n', body)
        self.assertNotIn('continue-on-error', job)
        self.assertNotIn('exit 1', job)

    def test_with_the_key_the_job_checks_out_main_mints_the_token_and_pushes_through_env_only(self):
        job = self.job('push')
        gated = "        if: steps.key.outputs.present == 'true'\n"
        self.assertEqual(job.count(gated), 3)
        self.assertRegex(job, r'uses: actions/checkout@[0-9a-f]{40} # v\d')
        self.assertIn('          ref: main\n          persist-credentials: false\n          fetch-depth: 0\n', job)
        self.assertEqual(re.findall(r'uses: ([^\s]+)', job),
                         [re.search(r'actions/checkout@[0-9a-f]{40}', job).group(0), self.PIN_ACTION])
        self.assertIn('        with:\n          app-id: ${{ vars.RDY_RELEASE_CONTROLLER_APP_ID }}\n'
                      '          private-key: ${{ secrets.RDY_RELEASE_CONTROLLER_APP_PRIVATE_KEY }}\n'
                      '          permission-contents: write\n', job)
        self.assertEqual(job.count('permission-'), 1)
        step = re.search(r'(?ms)^      - name: Push the candidate tag\n(.*?)(?=^      - |\Z)', job).group(1)
        self.assertIn(gated, step)
        self.assertEqual(dict(re.findall(r'(?m)^          ([A-Z_]+): (.*)$', step)),
                         {'GH_TOKEN': '${{ steps.token.outputs.token }}',
                          'PUSH_VERSION': '${{ needs.advance.outputs.version }}',
                          'PUSH_SHA': '${{ needs.advance.outputs.sha }}'})
        run_line = re.search(r'(?m)^        run: (.*)$', step).group(1)
        self.assertEqual(run_line, '/usr/bin/python3 -I -B scripts/ci/release_advance.py push')

    def test_every_expression_of_the_workflow_is_one_of_the_listed_ones(self):
        self.assertEqual(re.findall(r'\$\{\{[^}]*\}\}', self.CODE), [
            '${{ steps.plan.outputs.action }}', '${{ steps.plan.outputs.version }}', '${{ steps.plan.outputs.sha }}',
            '${{ github.token }}', '${{ inputs.version }}',
            '${{ secrets.RDY_RELEASE_CONTROLLER_APP_PRIVATE_KEY }}',
            '${{ needs.advance.outputs.version }}', '${{ needs.advance.outputs.sha }}',
            '${{ vars.RDY_RELEASE_CONTROLLER_APP_ID }}', '${{ secrets.RDY_RELEASE_CONTROLLER_APP_PRIVATE_KEY }}',
            '${{ steps.token.outputs.token }}', '${{ needs.advance.outputs.version }}',
            '${{ needs.advance.outputs.sha }}'])
        # no expression reaches a `run:` line
        for line in re.findall(r'(?m)^\s+run: .*$', self.CODE):
            self.assertNotIn('${{', line)
        self.assertEqual(len(re.findall(r'(?m)^\s+run: [|>]', self.CODE)), 1)   # only the key check is multi-line

    def test_no_dispatch_release_command_or_other_write_in_the_workflow(self):
        for word in ('workflow run', 'gh ', 'gh release', 'dispatches', 'curl', 'actions/github-script', 'git push',
                     'git tag', 'upload-artifact', 'id-token', 'actions: write', 'release.yml',
                     'release-evidence', 'release-approval', 'release-sign'):
            with self.subTest(word=word):
                self.assertNotIn(word, self.CODE)
        self.assertEqual(re.findall(r'(?m)^\s+contents: write', self.CODE), [])   # no job permission writes
        self.assertEqual(self.CODE.count('secrets.'), 2)
        self.assertEqual(self.job('advance').count('secrets'), 0)

    def test_the_script_has_one_write_the_ref_create_and_no_other_path(self):
        source = code_of(SCRIPT.read_text())
        for word in ("'PUT'", "'PATCH'", "'DELETE'", 'git push', 'gh workflow', 'gh release', 'dispatches', 'git tag',
                     'git config', 'urlopen(', 'os.system', 'shell=True', 'attestation'):
            with self.subTest(word=word):
                self.assertNotIn(word, source)
        self.assertEqual(source.count("method='POST'"), 1)
        self.assertEqual(source.count('.post('), 1)
        self.assertEqual(re.findall(r"'/git/refs'", source), ["'/git/refs'"])
        self.assertEqual(sorted(set(re.findall(r"\['git', '([a-z-]+)'", source))), ['rev-parse', 'show'])
        # no import beyond the standard library, and nothing that builds an attestation
        imports = set(re.findall(r'(?m)^import ([a-z_.]+)', source))
        self.assertLessEqual(imports, {'argparse', 'ast', 'json', 'os', 're', 'subprocess', 'sys',
                                       'urllib.error', 'urllib.parse', 'urllib.request'})
        self.assertNotRegex(source, r'(?m)^from ')
        for word in ('import gzip', 'b64encode', 'base64', 'prepare_dispatch', 'release_producers', 'zlib'):
            self.assertNotIn(word, source)

    def test_the_frozen_workflows_are_untouched_by_the_advancer(self):
        for name in ('release.yml', 'release-evidence.yml', 'release-approval.yml'):
            self.assertIn(PIN, text_of(name))
        self.assertNotIn('release-advance', ''.join(text_of(n) for n in ('release.yml', 'release-evidence.yml',
                                                                          'release-approval.yml')))


if __name__ == '__main__':
    unittest.main()
