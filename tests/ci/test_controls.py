"""Failure-path checks for the CI scripts and policies, with no network or product store."""
from contextlib import redirect_stderr, redirect_stdout
import hashlib
import http.client
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import select
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest import mock
import urllib.error
import urllib.request
import urllib.response

import yaml  # test-only, hash-pinned in tests/ci/requirements-release-producers.txt

try:
    import fcntl
except ImportError:  # Windows has none; only BenchLock takes locks
    fcntl = None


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

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / '.github/workflows'
FIXTURES = Path(__file__).resolve().parent / 'fixtures'


def workflow(name):
    """A workflow parsed with a YAML loader, so tests see policy and not layout."""
    return yaml.safe_load((WORKFLOWS / name).read_text())


def triggers(doc):
    """The `on:` block (PyYAML reads the key `on` as True)."""
    return doc.get('on', doc.get(True))


def steps_of(doc, job=None):
    jobs = doc['jobs'].values() if job is None else [doc['jobs'][job]]
    return [step for entry in jobs for step in entry.get('steps', [])]


def step_named(doc, name):
    found = [step for step in steps_of(doc) if step.get('name') == name]
    assert len(found) == 1, (name, len(found))
    return found[0]


def uses_steps(doc, action):
    return [step for step in steps_of(doc) if str(step.get('uses', '')).startswith(action + '@')]


def command_lines(step):
    """The commands of a `run:` step, without blank lines and comments."""
    return [line.strip() for line in step['run'].splitlines()
            if line.strip() and not line.strip().startswith('#')]


def glob_matches(pattern, path):
    """GitHub path-filter globs: `*` stays inside one folder, `**` crosses folders."""
    regex = re.sub(r'\\\*\\\*', '.*', re.escape(pattern))
    regex = regex.replace('\\*', '[^/]*')
    return re.fullmatch(regex, path) is not None


def load(name):
    spec = importlib.util.spec_from_file_location(name, ROOT / 'scripts/ci' / (name + '.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


TOOLS = load('install_tools')
SARIF = load('check_sarif')
SET_ASIDE = load('set_aside_profiles')


def report(score='8.1', results=True):
    return {'version': '2.1.0', 'runs': [{'tool': {'driver': {'name': 'CodeQL', 'rules': [
        {'id': 'test/rule', 'properties': {'security-severity': score}}]}},
        'invocations': [{'executionSuccessful': True}],
        'results': [{'ruleId': 'test/rule'}] if results else []}]}


class SarifPolicy(unittest.TestCase):
    def test_empty_result_report_does_not_assert_analysis_completion(self):
        self.assertEqual(SARIF.inspect_sarif(report(results=False))['blocking_results'], 0)

    def test_high_and_critical_block_low_remains_visible(self):
        for severity, expected in [('9.8', 1), ('7.0', 1), ('6.9', 0), ('0', 0)]:
            self.assertEqual(SARIF.inspect_sarif(report(severity))['blocking_results'], expected)

    def test_suppression_is_not_an_approved_waiver(self):
        item = report()
        item['runs'][0]['results'][0]['suppressions'] = [{'kind': 'inSource'}]
        self.assertEqual(SARIF.inspect_sarif(item)['blocking_results'], 1)

    def test_missing_or_unknown_results_refused(self):
        items = [{}, {'version': '2.1.0', 'runs': []}, report(), report()]
        del items[2]['runs'][0]['results']
        items[3]['runs'][0]['results'][0]['ruleId'] = 'not-in-rules'
        for item in items:
            with self.assertRaises((ValueError, KeyError)):
                SARIF.inspect_sarif(item)

    def test_empty_rule_inventory_refused(self):
        item = report(results=False)
        item['runs'][0]['tool']['driver']['rules'] = []
        with self.assertRaises(ValueError):
            SARIF.inspect_sarif(item)

    def test_invalid_severity_refused(self):
        for score in ['NaN', 'Infinity', '-1', '11', True, 'unknown']:
            with self.assertRaises(ValueError):
                SARIF.inspect_sarif(report(score))

    def test_analyzer_errors_are_not_clean(self):
        for invocation in [{'executionSuccessful': False},
                           {'executionSuccessful': True, 'toolExecutionNotifications': [{'level': 'error'}]},
                           {'executionSuccessful': True, 'toolConfigurationNotifications': [{'level': 'error'}]}]:
            item = report(results=False)
            item['runs'][0]['invocations'] = [invocation]
            with self.assertRaises(ValueError):
                SARIF.inspect_sarif(item)

    def test_codeql_consistency_self_checks_do_not_block(self):
        # Shape from hosted CodeQL 2.27.4 on Rust: an error-level count with no location.
        check = {'level': 'error', 'message': {'text': 'Ill-formed type mention'},
                 'descriptor': {'id': 'rust/diagnostics/type-inference-consistency-counts', 'index': 0}}
        for key in ('toolExecutionNotifications', 'toolConfigurationNotifications'):
            item = report(results=False)
            item['runs'][0]['invocations'] = [{'executionSuccessful': True, key: [check]}]
            with redirect_stderr(io.StringIO()) as err:
                SARIF.inspect_sarif(item)
            self.assertIn('type-inference-consistency-counts: Ill-formed type mention', err.getvalue())
        for descriptor in [None, {}, {'id': 7}, {'id': 'rust/diagnostics/extraction-errors'},
                           {'id': 'rust/diagnostics/type-inference-consistency-counts/x'},
                           {'id': 'rust/queries/type-inference-consistency-counts'}]:
            item = report(results=False)
            item['runs'][0]['invocations'] = [{'executionSuccessful': True, 'toolExecutionNotifications': [
                {'level': 'error', 'descriptor': descriptor}]}]
            with self.subTest(descriptor=descriptor), self.assertRaises(ValueError):
                SARIF.inspect_sarif(item)

    def test_unscored_error_blocks(self):
        item = report()
        del item['runs'][0]['tool']['driver']['rules'][0]['properties']['security-severity']
        item['runs'][0]['results'][0]['level'] = 'error'
        self.assertEqual(SARIF.inspect_sarif(item)['blocking_results'], 1)


class SarifComponents(unittest.TestCase):
    def document(self):
        # Reduced shape of successful hosted CodeQL 2.27.3 Actions analysis:
        # empty driver, query-pack extension and empty supporting extensions.
        return {'version': '2.1.0', 'runs': [{'tool': {
            'driver': {'name': 'CodeQL', 'semanticVersion': '2.27.3'},
            'extensions': [{'name': 'codeql-action/pr-diff-range', 'rules': []},
                           {'name': 'codeql/actions-queries', 'guid': 'dbfe174b-1af3-4d67-8c42-520a794df84b',
                            'rules': [{'id': 'actions/test', 'properties': {'security-severity': '9'}}]},
                           {'name': 'codeql/actions-all', 'rules': []}]},
            'invocations': [{'executionSuccessful': True, 'toolExecutionNotifications': []}], 'results': []}]}

    def result(self):
        return {'ruleId': 'actions/test', 'ruleIndex': 0,
                'rule': {'id': 'actions/test', 'index': 0, 'toolComponent': {'index': 1}}}

    def test_hosted_extension_shape_accepts_empty_results(self):
        self.assertEqual(SARIF.inspect_sarif(self.document()), {'results': 0, 'blocking_results': 0})

    def test_extension_result_uses_its_own_namespace(self):
        doc = self.document(); run = doc['runs'][0]
        run['tool']['driver']['rules'] = [{'id': 'actions/test', 'properties': {'security-severity': '0'}}]
        run['results'] = [self.result()]
        self.assertEqual(SARIF.inspect_sarif(doc)['blocking_results'], 1)
        run['results'][0]['suppressions'] = [{'kind': 'external'}]
        self.assertEqual(SARIF.inspect_sarif(doc)['blocking_results'], 1)

    def test_component_identity_and_index_must_agree(self):
        for ref in ({'index': 1, 'name': 'codeql/actions-queries'},
                    {'name': 'codeql/actions-queries'},
                    {'guid': 'dbfe174b-1af3-4d67-8c42-520a794df84b'}):
            doc = self.document(); result = self.result(); result['rule']['toolComponent'] = ref
            doc['runs'][0]['results'] = [result]
            self.assertEqual(SARIF.inspect_sarif(doc)['blocking_results'], 1)
        for ref in ({'index': 1, 'name': 'wrong'}, {'index': 0}, {'index': True},
                    {'index': -2}, {'index': 9}, {'index': '1'}, {'name': 'wrong'}, {'bogus': 'x'}, None):
            doc = self.document(); result = self.result(); result['rule']['toolComponent'] = ref
            doc['runs'][0]['results'] = [result]
            with self.subTest(ref=ref), self.assertRaises(ValueError): SARIF.inspect_sarif(doc)

    def test_mismatched_rule_ids_or_indexes_refuse(self):
        for key, value in (('ruleId', 'different'), ('ruleIndex', 1), ('ruleIndex', True)):
            doc = self.document(); result = self.result(); result[key] = value
            doc['runs'][0]['results'] = [result]
            with self.subTest(key=key), self.assertRaises(ValueError): SARIF.inspect_sarif(doc)

    def test_unqualified_extension_result_is_not_guessed(self):
        doc = self.document(); doc['runs'][0]['results'] = [{'ruleId': 'actions/test'}]
        with self.assertRaises(ValueError): SARIF.inspect_sarif(doc)

    def test_ambiguous_component_names_refuse(self):
        doc = self.document(); tool = doc['runs'][0]['tool']
        tool['extensions'].append({'name': 'codeql/actions-queries', 'rules': []})
        result = self.result(); result['rule']['toolComponent'] = {'name': 'codeql/actions-queries'}
        doc['runs'][0]['results'] = [result]
        with self.assertRaises(ValueError): SARIF.inspect_sarif(doc)

    def test_missing_malformed_or_empty_all_component_rules_refuse(self):
        for mutation in ('empty', 'missing-results', 'bad-extension', 'bad-rules', 'duplicate-rule'):
            doc = self.document(); run = doc['runs'][0]; component = run['tool']['extensions'][1]
            if mutation == 'empty': component['rules'] = []
            elif mutation == 'missing-results': del run['results']
            elif mutation == 'bad-extension': run['tool']['extensions'] = {}
            elif mutation == 'bad-rules': component['rules'] = None
            else: component['rules'] *= 2
            with self.subTest(mutation=mutation), self.assertRaises(ValueError): SARIF.inspect_sarif(doc)

    def test_legacy_driver_rule_index_still_enforces_policy(self):
        doc = report(); doc['runs'][0]['results'][0]['ruleIndex'] = 0
        self.assertEqual(SARIF.inspect_sarif(doc)['blocking_results'], 1)
        doc['runs'][0]['results'][0]['ruleIndex'] = 1
        with self.assertRaises(ValueError): SARIF.inspect_sarif(doc)


class SarifDiagnostics(unittest.TestCase):
    def document(self):
        doc = report()
        result = doc['runs'][0]['results'][0]
        result['message'] = {'text': 'SENSITIVE_FREE_TEXT'}
        result['locations'] = [{'physicalLocation': {
            'artifactLocation': {'uri': 'crates/example.rs', 'uriBaseId': '%SRCROOT%'},
            'region': {'startLine': 23, 'snippet': {'text': 'SENSITIVE_SOURCE'}}}}]
        return doc

    def inspect(self, doc):
        return SARIF.inspect_sarif(doc, {'crates/example.rs'})

    def test_only_bounded_identifiers_severity_and_tracked_location_emitted(self):
        summary = self.inspect(self.document())
        self.assertEqual(summary, {'results': 1, 'blocking_results': 1,
            'blocking_diagnostics': [{'rule_id': 'test/rule', 'severity': 8.1,
                                      'location': {'path': 'crates/example.rs', 'line': 23}}]})
        self.assertNotIn('SENSITIVE', json.dumps(summary))

    def test_arbitrary_uri_traversal_untracked_and_controls_withheld(self):
        for uri in ('/crates/example.rs', '../crates/example.rs', 'crates/../example.rs',
                    'crates//example.rs', './crates/example.rs', 'https://host/private',
                    'file:///private/example.rs', 'C:/private/example.rs', 'crates\\example.rs',
                    'crates/example.rs?key=PRIVATE', 'crates/example.rs#PRIVATE',
                    'crates/%2e%2e/private', 'crates/example\nPRIVATE.rs', 'untracked.rs',
                    'a' * 1025):
            doc = self.document()
            doc['runs'][0]['results'][0]['locations'][0]['physicalLocation']['artifactLocation']['uri'] = uri
            with self.subTest(uri=uri):
                summary = self.inspect(doc)
                self.assertEqual(summary['blocking_results'], 1)
                self.assertIsNone(summary['blocking_diagnostics'][0]['location'])

    def test_invalid_or_non_source_bases_and_lines_withheld(self):
        for base in ('PRIVATE', 'file:///private', 1):
            doc = self.document()
            doc['runs'][0]['results'][0]['locations'][0]['physicalLocation']['artifactLocation']['uriBaseId'] = base
            self.assertIsNone(self.inspect(doc)['blocking_diagnostics'][0]['location'])
        for line in (True, '23', 0, -1, 2147483648, None):
            doc = self.document()
            doc['runs'][0]['results'][0]['locations'][0]['physicalLocation']['region']['startLine'] = line
            self.assertIsNone(self.inspect(doc)['blocking_diagnostics'][0]['location'])

    def test_indexed_artifact_must_resolve_without_conflict(self):
        doc = self.document(); run = doc['runs'][0]
        physical = run['results'][0]['locations'][0]['physicalLocation']
        run['artifacts'] = [{'location': physical['artifactLocation']}]
        physical['artifactLocation'] = {'index': 0}
        self.assertEqual(self.inspect(doc)['blocking_diagnostics'][0]['location']['line'], 23)
        for artifact in ({'index': 0, 'uri': 'different.rs'}, {'index': True},
                         {'index': -1}, {'index': 99}, {'index': '0'}):
            physical['artifactLocation'] = artifact
            self.assertIsNone(self.inspect(doc)['blocking_diagnostics'][0]['location'])

    def test_unusable_location_shapes_do_not_hide_blocking_result(self):
        for locations in (None, {}, [None], [{}], [{'physicalLocation': None}],
                          [{'physicalLocation': {'artifactLocation': None}}]):
            doc = self.document(); doc['runs'][0]['results'][0]['locations'] = locations
            summary = self.inspect(doc)
            self.assertEqual(summary['blocking_results'], 1)
            self.assertIsNone(summary['blocking_diagnostics'][0]['location'])

    def test_invalid_identifier_is_withheld_without_waiver(self):
        for identifier in ('test/PRIVATE\nINJECTION', 'x' * 161):
            doc = self.document(); run = doc['runs'][0]
            run['tool']['driver']['rules'][0]['id'] = identifier
            run['results'][0]['ruleId'] = identifier
            summary = self.inspect(doc)
            self.assertEqual(summary['blocking_results'], 1)
            self.assertEqual(summary['blocking_diagnostics'][0]['rule_id'], '[withheld-invalid-identifier]')

    def test_diagnostics_preserve_scores_suppression_and_unscored_errors(self):
        for score, expected in (('6.9', 0), ('7.0', 1), ('9.8', 1)):
            doc = self.document(); run = doc['runs'][0]
            run['tool']['driver']['rules'][0]['properties']['security-severity'] = score
            run['results'][0]['suppressions'] = [{'kind': 'external'}]
            summary = self.inspect(doc)
            self.assertEqual(summary['blocking_results'], expected)
            self.assertEqual(len(summary['blocking_diagnostics']), expected)
        doc = self.document(); run = doc['runs'][0]
        run['tool']['driver']['rules'][0]['properties'] = {}
        run['results'][0]['level'] = 'error'
        self.assertEqual(self.inspect(doc)['blocking_diagnostics'][0]['severity'], 'unscored-error')

    def test_sarif_step_logs_every_result_and_does_not_block_on_them(self):
        with tempfile.TemporaryDirectory() as directory:
            doc = self.document(); doc['runs'][0]['results'] *= 101
            for filename in ('one.sarif', 'two.sarif'):
                (Path(directory) / filename).write_text(json.dumps(doc))
            summary_file = Path(directory) / 'summary.md'
            output = io.StringIO()
            with mock.patch.object(SARIF.subprocess, 'check_output', return_value=b'crates/example.rs\0'), \
                 mock.patch.dict(SARIF.os.environ, {'GITHUB_STEP_SUMMARY': str(summary_file)}), \
                 redirect_stdout(output):
                self.assertEqual(SARIF.main(['sarif', directory]), 0)
            lines = output.getvalue().splitlines()
            self.assertIn('2 file(s), 202 result(s), 202 high or critical', lines[0])
            self.assertEqual(lines[1], 'test/rule  high 8.1  crates/example.rs:23')
            self.assertEqual(len([line for line in lines if line.startswith('test/rule')]), 202)
            self.assertEqual(len(lines), 203)
            self.assertNotIn('SENSITIVE', output.getvalue())
            summary = summary_file.read_text()
            self.assertEqual(summary.count('`test/rule  high 8.1  crates/example.rs:23`'), 100)
            self.assertIn('102 more not shown here. The full list is in the job log and in the codeql-sarif '
                          'artifact.', summary)

    def test_short_summary_lists_everything_without_a_note(self):
        with tempfile.TemporaryDirectory() as directory:
            summary_file = Path(directory) / 'summary.md'
            with mock.patch.dict(SARIF.os.environ, {'GITHUB_STEP_SUMMARY': str(summary_file)}):
                SARIF.write_summary('Title', ['line'] * 100)
            self.assertEqual(summary_file.read_text().count('- `line`'), 100)
            self.assertNotIn('more not shown', summary_file.read_text())

    def test_sarif_step_labels_critical_and_unscored_errors(self):
        self.assertEqual(SARIF.severity_label(9.8), 'critical 9.8')
        self.assertEqual(SARIF.severity_label(7.0), 'high 7')
        self.assertEqual(SARIF.severity_label('unscored-error'), 'error (no security severity)')
        self.assertEqual(SARIF.result_lines([{'rule_id': 'r', 'severity': 7.5, 'location': None}]),
                         ['r  high 7.5  (location withheld)'])

    def test_sarif_step_still_fails_on_analyzer_errors_and_bad_sarif(self):
        with tempfile.TemporaryDirectory() as directory:
            doc = self.document(); doc['runs'][0]['invocations'] = [{'executionSuccessful': False}]
            (Path(directory) / 'report.sarif').write_text(json.dumps(doc))
            with mock.patch.object(SARIF.subprocess, 'check_output', return_value=b'crates/example.rs\0'):
                with self.assertRaises(ValueError):
                    SARIF.main(['sarif', directory])
                (Path(directory) / 'report.sarif').write_text('{not json')
                with self.assertRaises(ValueError):
                    SARIF.main(['sarif', directory])
        with tempfile.TemporaryDirectory() as empty:
            with self.assertRaises(ValueError):
                SARIF.main(['sarif', empty])

    def test_invocations_must_state_execution_as_a_boolean(self):
        def run(invocations, delete=False):
            doc = self.document()
            if delete:
                del doc['runs'][0]['invocations']
            else:
                doc['runs'][0]['invocations'] = invocations
            with tempfile.TemporaryDirectory() as directory:
                (Path(directory) / 'report.sarif').write_text(json.dumps(doc))
                with mock.patch.object(SARIF.subprocess, 'check_output', return_value=b'crates/example.rs\0'), \
                     redirect_stdout(io.StringIO()):
                    return SARIF.main(['sarif', directory])
        with self.assertRaises(ValueError):
            run(None, delete=True)
        for invocations in ([], None, {}, [None], [{}], [{'executionSuccessful': 'false'}],
                            [{'executionSuccessful': 'true'}], [{'executionSuccessful': 0}],
                            [{'executionSuccessful': 1}], [{'executionSuccessful': None}],
                            [{'executionSuccessful': True}, {}],
                            [{'executionSuccessful': True, 'toolExecutionNotifications': {}}],
                            [{'executionSuccessful': True, 'toolConfigurationNotifications': [None]}]):
            with self.subTest(invocations=invocations), self.assertRaises(ValueError):
                run(invocations)
        self.assertEqual(run([{'executionSuccessful': True, 'toolExecutionNotifications': [{'level': 'note'}]}]), 0)

    def test_missing_repository_inventory_fails_closed(self):
        with tempfile.TemporaryDirectory() as directory:
            (Path(directory) / 'report.sarif').write_text(json.dumps(self.document()))
            with mock.patch.object(SARIF.subprocess, 'check_output',
                                   side_effect=subprocess.CalledProcessError(1, 'git')):
                with self.assertRaises(subprocess.CalledProcessError):
                    SARIF.main(['sarif', directory])


def alert(number=1, state='open', level='high', tool='CodeQL', category='/language:rust/'):
    """The fields of a code-scanning alert that the gate reads."""
    return {'number': number, 'state': state,
            'rule': {'id': 'rust/test-rule', 'severity': 'error', 'security_severity_level': level},
            'tool': {'name': tool, 'version': '2.27.3'},
            'most_recent_instance': {'ref': 'refs/pull/7/merge', 'category': category, 'state': state,
                                     'location': {'path': 'crates/example.rs', 'start_line': 12}}}


class FakeResponse(io.BytesIO):
    """A response whose headers are a real HTTPMessage, so repeated Link fields stay separate."""
    def __init__(self, body, links=()):
        super().__init__(body)
        self.headers = http.client.HTTPMessage()
        for value in links:
            self.headers['Link'] = value

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()


ALERTS_URL = 'https://api.github.com/repos/owner/repo/code-scanning/alerts'
QUERY = 'tool_name=CodeQL&ref=refs%2Fpull%2F7%2Fmerge&state=open&per_page=100'
SERVER_URL = 'https://example.invalid/repositories/987/code-scanning/alerts?severity=low&page='
NEXT = '<' + SERVER_URL + '2>; rel="next"'
PREV = '<' + SERVER_URL + '1>; rel="prev"'


def built(page):
    return ALERTS_URL + '?' + QUERY + '&page=' + str(page)


def respond(*pages):
    """Each page is a body, or (body, [Link field values])."""
    responses = iter([FakeResponse(json.dumps(page[0]).encode(), page[1]) if isinstance(page, tuple)
                      else FakeResponse(json.dumps(page).encode()) for page in pages])
    requests = []

    def urlopen(request, timeout):
        requests.append(request)
        return next(responses)
    return urlopen, requests


ENV = {'GITHUB_REPOSITORY': 'owner/repo', 'GITHUB_TOKEN': 'x', 'GITHUB_API_URL': 'https://api.github.com'}


class AlertGate(unittest.TestCase):
    def decide(self, *alerts):
        return SARIF.blocking_alerts(list(alerts), 'CodeQL')

    def test_open_high_and_critical_block(self):
        self.assertEqual([a['number'] for a in self.decide(alert(1), alert(2, level='critical'))], [1, 2])

    def test_dismissed_or_fixed_high_does_not_block(self):
        self.assertEqual(self.decide(alert(state='dismissed'), alert(state='fixed'),
                                     alert(level='critical', state='dismissed')), [])

    def test_open_medium_low_or_unscored_does_not_block(self):
        self.assertEqual(self.decide(alert(level='medium'), alert(level='low'), alert(level=None)), [])

    def test_other_tool_does_not_block(self):
        self.assertEqual(self.decide(alert(tool='Other'), alert(tool='Other', level='critical')), [])

    def test_any_category_blocks(self):
        found = self.decide(alert(1, category='/language:actions/'), alert(2, category='/language:rust'),
                            alert(3, category='other'), alert(4, category=None))
        self.assertEqual([a['number'] for a in found], [1, 2, 3, 4])

    def test_malformed_alerts_refuse(self):
        for broken in ({}, None, dict(alert(), number='1'), dict(alert(), state=None),
                       dict(alert(), rule=None), dict(alert(), tool=None),
                       dict(alert(), most_recent_instance=None)):
            with self.subTest(broken=broken), self.assertRaises(ValueError):
                self.decide(broken)
        with self.assertRaises(ValueError):
            SARIF.blocking_alerts({}, 'CodeQL')

    def test_unknown_states_refuse(self):
        for state in ('unexpected', 'OPEN', 'closed', 'auto_dismissed', '', 1, None):
            with self.subTest(state=state), self.assertRaises(ValueError):
                self.decide(alert(state=state))

    def test_tool_without_a_name_refuses(self):
        for tool in ({}, {'name': ''}, {'name': None}, {'name': 5}):
            with self.subTest(tool=tool), self.assertRaises(ValueError):
                self.decide(dict(alert(), tool=tool))

    def test_unknown_or_missing_security_severity_refuses(self):
        for level in ('HIGH', 'Critical', 'severe', '', 8, True, ['high']):
            with self.subTest(level=level), self.assertRaises(ValueError):
                self.decide(alert(level=level))
        missing = alert()
        del missing['rule']['security_severity_level']
        with self.assertRaises(ValueError):
            self.decide(missing)
        self.assertEqual(self.decide(alert(level=None)), [])

    def test_unreadable_alert_fails_the_gate(self):
        for broken in (alert(state='unexpected'), dict(alert(), tool={}), alert(level='HIGH')):
            urlopen, _ = respond([broken])
            with self.subTest(broken=broken), self.assertRaises(SARIF.AlertQueryError):
                self.run_gate(urlopen)

    def run_gate(self, urlopen, ref='refs/pull/7/merge', env=ENV):
        output = io.StringIO()
        with mock.patch.object(SARIF, 'urlopen', urlopen), \
             mock.patch.dict(SARIF.os.environ, env, clear=True), redirect_stdout(output):
            code = SARIF.main(['alerts', '--tool', 'CodeQL', '--ref', ref])
        return code, output.getvalue()

    def test_gate_pages_through_alerts_and_prints_each_blocking_one(self):
        urlopen, requests = respond(([alert(n, level='medium') for n in range(1, 101)], [NEXT]), [alert(101), alert(102, state='dismissed')])
        code, output = self.run_gate(urlopen)
        self.assertEqual(code, 1)
        self.assertIn('#101  rust/test-rule  high  crates/example.rs:12', output)
        self.assertNotIn('#102', output)
        self.assertEqual([r.full_url for r in requests], [built(1), built(2)])

    def test_separate_link_fields_are_all_read(self):
        urlopen, requests = respond(([], [PREV, NEXT]), [alert(1)])
        self.assertEqual(self.run_gate(urlopen)[0], 1)
        self.assertEqual([r.full_url for r in requests], [built(1), built(2)])

    def test_short_or_empty_page_with_next_goes_on(self):
        for first in ([alert(1, level='medium')], []):
            urlopen, requests = respond((first, [NEXT]), ([], [PREV, NEXT]), [alert(3)])
            with self.subTest(first=first):
                code, output = self.run_gate(urlopen)
                self.assertEqual(code, 1)
                self.assertIn('#3  rust/test-rule', output)
                self.assertEqual([r.full_url for r in requests], [built(1), built(2), built(3)])

    def test_full_page_without_next_goes_on_until_an_empty_page(self):
        urlopen, requests = respond([alert(n, level='medium') for n in range(1, 101)], [])
        self.assertEqual(self.run_gate(urlopen)[0], 0)
        self.assertEqual([r.full_url for r in requests], [built(1), built(2)])

    def test_short_page_without_next_ends_the_list(self):
        urlopen, requests = respond(([alert(1, level='medium')], [PREV]), [alert(2)])
        self.assertEqual(self.run_gate(urlopen)[0], 0)
        self.assertEqual([r.full_url for r in requests], [built(1)])

    def test_server_urls_are_never_requested(self):
        urlopen, requests = respond(([], [NEXT]), ([], [NEXT]), [])
        self.run_gate(urlopen)
        self.assertEqual([r.full_url for r in requests], [built(1), built(2), built(3)])
        self.assertFalse(any('example.invalid' in r.full_url for r in requests))

    def test_relations_compare_case_insensitively_and_may_be_listed(self):
        for link in ('<' + SERVER_URL + '2>; rel="Next"', '<' + SERVER_URL + '2>; REL="next"',
                     '<' + SERVER_URL + '2>; Rel = "NEXT"', '<' + SERVER_URL + '2>; rel="prev next"',
                     '<' + SERVER_URL + '2>; title="x"; rel="last Next"'):
            urlopen, requests = respond(([], [link]), [alert(2)])
            with self.subTest(link=link):
                self.assertEqual(self.run_gate(urlopen)[0], 1)
                self.assertEqual([r.full_url for r in requests], [built(1), built(2)])
        for link in ('<' + SERVER_URL + '2>; rel="nextpage"', '<' + SERVER_URL + '2>; title="next"'):
            urlopen, requests = respond(([], [link]), [alert(2)])
            with self.subTest(link=link):
                self.assertEqual(self.run_gate(urlopen)[0], 0)
                self.assertEqual(len(requests), 1)

    def test_malformed_link_fails_the_gate(self):
        for links in (['not a link header'], [NEXT, 'garbage'], ['<x>; rel=next'], ['<a b>; rel="next"']):
            urlopen, _ = respond(([], links), [alert(1, level='medium')])
            with self.subTest(links=links), self.assertRaisesRegex(SARIF.AlertQueryError, 'Link'):
                self.run_gate(urlopen)

    def test_page_cap_is_a_failure(self):
        urlopen, _ = respond(*[([], [NEXT]) for _ in range(4)])
        with mock.patch.object(SARIF, 'MAX_PAGES', 3), self.assertRaisesRegex(SARIF.AlertQueryError, 'pages'):
            self.run_gate(urlopen)

    def test_redirects_are_refused_by_the_real_handler(self):
        """urllib's own redirect processing runs; only the HTTPS transport is replaced."""
        targets = ('https://api.github.com/repos/other/repo/code-scanning/alerts?severity=low',
                   'https://example.invalid/repos/owner/repo/code-scanning/alerts')
        for code in (301, 302, 303, 307, 308, 300):
            for target in targets:
                sent = []

                def https_open(handler, request):
                    sent.append((request.full_url, request.get_header('Authorization')))
                    headers = http.client.HTTPMessage()
                    headers['Location'] = target
                    headers['Content-Type'] = 'application/json'
                    response = urllib.response.addinfourl(io.BytesIO(b'[]'), headers, request.full_url, code)
                    response.msg = 'Redirect'
                    return response
                with self.subTest(code=code, target=target), \
                     mock.patch.object(urllib.request.HTTPSHandler, 'https_open', https_open), \
                     mock.patch.dict(SARIF.os.environ, ENV, clear=True), redirect_stdout(io.StringIO()):
                    with self.assertRaisesRegex(SARIF.AlertQueryError, 'redirect'):
                        SARIF.main(['alerts', '--tool', 'CodeQL', '--ref', 'refs/pull/7/merge'])
                    self.assertEqual(sent, [(built(1), 'Bearer x')])

    def test_real_handler_reads_a_plain_answer(self):
        sent = []

        def https_open(handler, request):
            sent.append(request.full_url)
            headers = http.client.HTTPMessage()
            response = urllib.response.addinfourl(io.BytesIO(json.dumps([alert(1)]).encode()), headers,
                                                  request.full_url, 200)
            response.msg = 'OK'
            return response
        with mock.patch.object(urllib.request.HTTPSHandler, 'https_open', https_open), \
             mock.patch.dict(SARIF.os.environ, ENV, clear=True), redirect_stdout(io.StringIO()):
            self.assertEqual(SARIF.main(['alerts', '--tool', 'CodeQL', '--ref', 'refs/pull/7/merge']), 1)
        self.assertEqual(sent, [built(1)])

    def test_gate_passes_when_only_dismissed_or_lower_alerts_are_open(self):
        urlopen, _ = respond([alert(1, state='dismissed'), alert(2, level='medium')])
        self.assertEqual(self.run_gate(urlopen, ref='refs/heads/main')[0], 0)
        urlopen, _ = respond([])
        self.assertEqual(self.run_gate(urlopen)[0], 0)

    def test_api_errors_fail_the_gate(self):
        def forbidden(request, timeout):
            raise urllib.error.HTTPError(request.full_url, 403, 'Forbidden', {},
                                         io.BytesIO(b'{"message": "Resource not accessible by integration"}'))

        def offline(request, timeout):
            raise urllib.error.URLError('no route')
        not_a_list, _ = respond({'message': 'no analysis found'})
        for urlopen in (forbidden, offline, not_a_list):
            with self.subTest(urlopen=urlopen), self.assertRaises(SARIF.AlertQueryError):
                self.run_gate(urlopen)
        with self.assertRaisesRegex(SARIF.AlertQueryError, 'HTTP 403 Resource not accessible'):
            self.run_gate(forbidden)

    def test_missing_token_repository_or_ref_fails_the_gate(self):
        urlopen, _ = respond([])
        for env in (dict(ENV, GITHUB_TOKEN=''), {k: v for k, v in ENV.items() if k != 'GITHUB_REPOSITORY'},
                    dict(ENV, GITHUB_API_URL='http://api.github.com')):
            with self.subTest(env=env), self.assertRaises(SARIF.AlertQueryError):
                self.run_gate(urlopen, env=env)
        for ref in ('', 'main', 'refs/pull/7/merge\nx'):
            with self.subTest(ref=ref), self.assertRaises(SARIF.AlertQueryError):
                self.run_gate(urlopen, ref=ref)

    def test_malformed_alert_in_response_fails_the_gate(self):
        urlopen, _ = respond([{'number': 1}])
        with self.assertRaises(SARIF.AlertQueryError):
            self.run_gate(urlopen)


def gitleaks_config():
    return tomllib.loads((ROOT / 'scripts/ci/gitleaks.toml').read_text())


def allowlisted(config, path, secret, line, rule='generic-api-key'):
    """The gitleaks allowlist decision for one finding (global allowlists only)."""
    for entry in config.get('allowlists', []):
        if entry.get('targetRules') and rule not in entry['targetRules']:
            continue
        target = {'secret': secret, 'line': line}[entry.get('regexTarget', 'secret')]
        if entry.get('condition', 'OR') not in ('OR', 'AND'):
            raise ValueError('unknown condition')
        checks = []
        if 'paths' in entry:
            checks.append(any(re.search(pattern, path) for pattern in entry['paths']))
        if 'regexes' in entry:
            checks.append(any(re.search(pattern, target) for pattern in entry['regexes']))
        if (all(checks) if entry.get('condition', 'OR') == 'AND' else any(checks)):
            return True
    return False


def tracked(prefix='crates/'):
    names = subprocess.check_output(['git', 'ls-files', '-z', '--', prefix], cwd=ROOT).decode().split('\0')
    return [name for name in names if name]


# Today's generic-api-key hits outside the fixture and golden directories: the synthetic values
# per file. Each must be in its file and be allowlisted by shape, not by line.
SYNTHETIC = {
    'crates/rdy-cli/src/brief_text.rs': ['0123456789abcdef0123', 'abcdef0123456789', '0123456789abcdef'],
    'crates/rdy-engine/tests/hub/hub_http.rs': ['rdyh_a_0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcd2F6gYf',
                                            'rdyx_a_TESTVECTORTESTVECTORTESTVECTORTESTVECTOR2kpMVZ'],
    'crates/rdy-qa/tests/cli/cli_hub_auth.rs': ['rdyh_a_0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcd2F6gYf',
                                                'rdyh_r_efghijklmnopqrstuvwxyz0123456789ABCDEFGH3qAvLC',
                                                'rdyx_a_TESTVECTORTESTVECTORTESTVECTORTESTVECTOR2kpMVZ',
                                                'rdyh_p_000000000000000000000000000000000000000025UVUe'],
    'crates/rdy-qa/tests/mcp/mcp_hub_auth.rs': ['rdyh_a_0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcd2F6gYf',
                                                'rdyh_r_efghijklmnopqrstuvwxyz0123456789ABCDEFGH3qAvLC'],
    'crates/rdy-qa/tests/mcp/mcp_hub_keys.rs': ['rdyh_a_0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcd2F6gYf',
                                                'rdyh_r_efghijklmnopqrstuvwxyz0123456789ABCDEFGH3qAvLC'],
}
FINGERPRINT_FILES = ['crates/rdy-engine/tests/config/signing_crypto.rs']
FIXTURE_FILES = [
    'crates/rdy-qa/fixtures/dump/v2-s14.expect.json', 'crates/rdy-qa/fixtures/dump/v2-s15-holder.expect.json',
    'crates/rdy-qa/fixtures/dump/v2-s15.expect.json', 'crates/rdy-qa/fixtures/dump/v3-s16-chain.expect.json',
    'crates/rdy-qa/fixtures/dump/v3-s16-holder-chain.expect.json',
    'crates/rdy-qa/fixtures/dump/v3-s16-holder.expect.json', 'crates/rdy-qa/fixtures/dump/v3-s16.expect.json',
    'crates/rdy-qa/fixtures/sync/v1-s15.expect.json', 'crates/rdy-qa/tests/golden/mcp/rdy_brief--doc.json',
    'crates/rdy-qa/tests/golden/mcp/rdy_write--refused-brief-required.json',
]
# Built from parts so that no literal here looks like a credential to the scanner.
REALISTIC_HUB = 'rdyh_a_' + 'Vq3ZtK8mWp1xRb7LcN4yHd2JfG6sTa9QeU5oBk0P' + 'r8YtXw'
REALISTIC_HEX = '9f3ac27e' + '5b18d460ab3c'
REALISTIC_B64 = 'Zk4pQw9' + 'rT2mXv7LcB1nYh5JdG8sKa3UeF6oWi0Rq4tPz2M'


class SecretAllowlists(unittest.TestCase):
    def setUp(self):
        self.assertIsNotNone(tomllib, TOML_MISSING)  # a missing parser fails the allowlist checks, never skips them
        self.config = gitleaks_config()

    def test_config_extends_defaults_and_every_allowlist_is_described(self):
        self.assertEqual(self.config['extend'], {'useDefault': True})
        self.assertNotIn('allowlist', self.config)
        self.assertGreater(len(self.config['allowlists']), 0)
        for entry in self.config['allowlists']:
            self.assertLessEqual(set(entry), {'description', 'condition', 'paths', 'regexes', 'targetRules'})
            self.assertTrue(entry['description'].strip())
            self.assertIn(entry.get('condition', 'OR'), ('OR', 'AND'))
            for pattern in entry.get('paths', []) + entry.get('regexes', []):
                # The scanner uses RE2: no lookaround or backreference, so Python agrees with it.
                self.assertIsNone(re.search(r'\(\?[=!<]|\\[1-9]', pattern), pattern)

    def test_path_allowlists_exist_and_never_cover_a_src_tree(self):
        files = tracked()
        sources = [name for name in files if re.match(r'crates/[^/]+/src/', name)]
        self.assertGreater(len(sources), 0)
        for entry in self.config['allowlists']:
            for pattern in entry.get('paths', []):
                with self.subTest(pattern=pattern):
                    self.assertTrue(any(re.search(pattern, name) for name in files), 'no tracked file')
                    self.assertEqual([name for name in sources if re.search(pattern, name)], [])

    def test_fixture_and_golden_files_are_allowlisted_by_path(self):
        for path in FIXTURE_FILES:
            with self.subTest(path=path):
                self.assertTrue((ROOT / path).is_file())
                self.assertTrue(allowlisted(self.config, path, REALISTIC_HEX, 'x'))
                self.assertTrue(allowlisted(self.config, './' + path, REALISTIC_HEX, 'x'))

    def test_synthetic_values_are_allowlisted_by_shape(self):
        for path, values in SYNTHETIC.items():
            text = (ROOT / path).read_text()
            for value in values:
                with self.subTest(path=path, value=value):
                    self.assertIn(value, text)
                    line = next(line for line in text.splitlines() if value in line)
                    self.assertTrue(allowlisted(self.config, path, value, line))

    def test_public_key_fingerprints_are_allowlisted_in_their_file_only(self):
        for path in FINGERPRINT_FILES:
            lines = [line for line in (ROOT / path).read_text().splitlines() if 'key SHA256:' in line]
            self.assertEqual(len(lines), 2)
            for line in lines:
                value = re.search(r'key SHA256:([A-Za-z0-9+/]{43})', line).group(1)
                with self.subTest(line=line):
                    self.assertTrue(allowlisted(self.config, path, value, line))
                    self.assertFalse(allowlisted(self.config, 'crates/rdy-engine/src/hub.rs', value, line))
                    self.assertFalse(allowlisted(self.config, 'crates/rdy-engine/tests/other.rs', value, line))

    def test_contract_domain_label_is_allowlisted_in_its_file_only(self):
        path = 'crates/rdy-qa/tests/release/release_contract.rs'
        value = 'rdy-tension-vkey-2'
        line = next(line for line in (ROOT / path).read_text().splitlines() if value in line)
        self.assertTrue(allowlisted(self.config, path, value, line))
        self.assertFalse(allowlisted(self.config, 'crates/rdy-engine/src/tensions.rs', value, line))
        self.assertFalse(allowlisted(self.config, path, value + 'x', line))
        self.assertFalse(allowlisted(self.config, path, REALISTIC_B64, line))

    def test_a_secret_beside_a_fingerprint_comment_is_not_allowlisted(self):
        fingerprint = re.search(r'key SHA256:([A-Za-z0-9+/]{43})',
                                (ROOT / FINGERPRINT_FILES[0]).read_text()).group(0)
        line = 'let auth = "' + REALISTIC_HUB + '"; // ' + fingerprint
        for path in ('crates/rdy-engine/src/hub.rs', FINGERPRINT_FILES[0]):
            for secret in (REALISTIC_HUB, REALISTIC_B64):
                with self.subTest(path=path, secret=secret):
                    self.assertFalse(allowlisted(self.config, path, secret, line))

    def test_realistic_values_outside_the_shapes_and_paths_are_not_allowlisted(self):
        cases = [
            ('crates/rdy-engine/src/hub.rs', REALISTIC_HUB, '"access' + '_token":"' + REALISTIC_HUB + '"'),
            ('crates/rdy-engine/tests/hub/hub_http.rs', REALISTIC_HUB, '"access' + '_token":"' + REALISTIC_HUB + '"'),
            ('crates/rdy-cli/src/brief_text.rs', REALISTIC_HEX, '"tok' + 'en": "' + REALISTIC_HEX + '"'),
            ('crates/rdy-engine/tests/config/signing_crypto.rs', REALISTIC_B64, 'sec' + 'ret = "' + REALISTIC_B64 + '"'),
            ('crates/rdy-qa/src/fixtures/example.rs', REALISTIC_HEX, 'x'),
            ('crates/rdy-qa/fixtures-old/example.json', REALISTIC_HEX, 'x'),
            ('crates/rdy-qa/tests/golden.rs', REALISTIC_HEX, 'x'),
            ('crates/rdy-engine/tests/hub/hub_http.rs', 'rdyh_a_0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcd2F6gYfX', 'x'),
            ('crates/rdy-cli/src/brief_text.rs', '0123456789abcdef01234', 'x'),
        ]
        for path, secret, line in cases:
            with self.subTest(path=path, secret=secret):
                self.assertFalse(allowlisted(self.config, path, secret, line))

    def test_shape_allowlists_apply_to_the_generic_rule_only(self):
        value = SYNTHETIC['crates/rdy-engine/tests/hub/hub_http.rs'][0]
        self.assertFalse(allowlisted(self.config, 'crates/rdy-engine/tests/hub/hub_http.rs', value, 'x',
                                     rule='another-rule'))


class ToolArchive(unittest.TestCase):
    @staticmethod
    def archive(entries):
        output = io.BytesIO()
        with tarfile.open(fileobj=output, mode='w:gz') as tar:
            for name, kind in entries:
                member = tarfile.TarInfo(name)
                if kind == 'file':
                    member.size = 4
                    tar.addfile(member, io.BytesIO(b'tool'))
                elif kind == 'link':
                    member.type = tarfile.SYMTYPE
                    member.linkname = '/tmp/outside'
                    tar.addfile(member)
                else:
                    member.type = tarfile.CHRTYPE
                    tar.addfile(member)
        return output.getvalue()

    def extract(self, entries):
        data = self.archive(entries)
        return TOOLS.extract_binary(data, hashlib.sha256(data).hexdigest(), 'tool')

    def test_regular_exact_binary_only(self):
        self.assertEqual(self.extract([('package/LICENSE', 'file'), ('package/tool', 'file')]), b'tool')

    def test_bad_hash_refused_before_tar(self):
        with self.assertRaises(ValueError):
            TOOLS.extract_binary(b'not-an-archive', '0' * 64, 'tool')

    def test_path_escape_links_devices_duplicates_missing_refused(self):
        for entries in [[('../tool', 'file')], [('/tool', 'file')], [('tool', 'link')],
                        [('tool', 'device')], [('x/tool', 'file'), ('y/tool', 'file')], [('other', 'file')]]:
            with self.assertRaises(ValueError):
                self.extract(entries)


class ToolDownload(unittest.TestCase):
    # Runs f17ab534 and 6f62675a: GitHub timed out unauthenticated requests (incident 2026-11-08
    # 10:36Z to 12:32Z), urlopen raised, and the refusal named neither the tool nor the cause.
    URL = 'https://github.com/owner/tool/releases/download/v1/tool.tar.gz'

    class Body(io.BytesIO):
        def geturl(self):
            return ToolDownload.URL

        def __enter__(self):
            return self

        def __exit__(self, *exc):
            self.close()

    def run_download(self, outcomes):
        calls, sleeps = [], []
        outcomes = iter(outcomes)

        def urlopen(request, timeout):
            calls.append((request.full_url, timeout))
            outcome = next(outcomes)
            if isinstance(outcome, BaseException):
                raise outcome
            return self.Body(outcome)
        return TOOLS.download(self.URL, urlopen=urlopen, sleep=sleeps.append), calls, sleeps

    def test_transient_network_errors_are_retried_then_the_body_is_returned(self):
        body, calls, sleeps = self.run_download([
            TimeoutError('timed out'),
            urllib.error.URLError(ConnectionResetError()),
            urllib.error.HTTPError(self.URL, 503, 'unavailable', {}, None),
            b'archive'])
        self.assertEqual(body, b'archive')
        self.assertEqual(len(calls), 4)
        self.assertEqual(sleeps, list(TOOLS.RETRY_DELAYS))

    def test_retries_are_bounded(self):
        with self.assertRaises(TimeoutError):
            self.run_download([TimeoutError('timed out')] * (len(TOOLS.RETRY_DELAYS) + 1))

    def test_a_client_error_is_not_retried(self):
        with self.assertRaises(urllib.error.HTTPError):
            self.run_download([urllib.error.HTTPError(self.URL, 404, 'not found', {}, None), b'x'])

    def test_a_retried_download_is_still_verified(self):
        payload = ToolArchive.archive([('tool', 'file')])
        manifest = {'tools': {'tool': {'version': '1', 'platforms': {'K': {
            'url': self.URL, 'sha256': '0' * 64, 'binary': 'tool'}}}}}
        with tempfile.TemporaryDirectory() as out, \
                mock.patch.object(TOOLS, 'download', return_value=payload) as download:
            with self.assertRaises(SystemExit) as refused:
                TOOLS.install(manifest, 'K', Path(out), ['tool'])
            self.assertEqual(os.listdir(out), [])
        download.assert_called_once()
        self.assertIn('tool: tool archive digest/size mismatch', str(refused.exception))
        self.assertIn('no unverified executable was run', str(refused.exception))

    def test_the_refusal_names_the_tool_and_the_network_cause(self):
        manifest = {'tools': {'gitleaks': {'version': '1', 'platforms': {'K': {
            'url': self.URL, 'sha256': '0' * 64, 'binary': 'gitleaks'}}}}}
        error = urllib.error.URLError(TimeoutError('timed out'))
        with tempfile.TemporaryDirectory() as out, \
                mock.patch.object(TOOLS, 'download', side_effect=error):
            with self.assertRaises(SystemExit) as refused:
                TOOLS.install(manifest, 'K', Path(out), ['gitleaks'])
        self.assertIn('gitleaks: download failed (TimeoutError)', str(refused.exception))



PROFILE_ROOT = 'target/llvm-cov-target'
CORRUPT_HEADER = 'error: {p}: invalid instrumentation profile data (file header is corrupt)\n'
# The stub llvm-profdata reads the part of a profile before the first "|" as its behaviour.
# Each entry is (stderr template, status); a negative status kills the stub with that signal.
STUB_TABLE = {
    'corrupt': (CORRUPT_HEADER, 1),
    'suffix': (CORRUPT_HEADER[:-1] + ' x\n', 1),
    'second': (CORRUPT_HEADER + 'note: more\n', 1),
    'nolf': (CORRUPT_HEADER[:-1], 1),
    'status2': (CORRUPT_HEADER, 2),
    'signal': (CORRUPT_HEADER, -9),
    'badmagic': ('error: {p}: invalid instrumentation profile data (bad magic)\n', 1),
    'incomplete': ('error: {p}: unrecognized instrumentation profile encoding format\n'
                   'note: Perhaps you forgot to use the --sample or --memory option?\n', 1),
    'version': ('error: {p}: unsupported instrumentation profile format version\n', 1),
    'body': ('error: {p}: malformed instrumentation profile data\n', 1),
    'perm': ('error: {p}: Permission denied\n', 1),
    'big': ('x' * 200000 + '\n', 3),
}
STUB_SOURCE = """#!{exe}
import json, os, signal, sys
with open(os.environ['STUB_LOG'], 'a') as log:
    log.write(json.dumps(sys.argv[1:]) + '\\n')
if len(sys.argv) != 3 or sys.argv[1] != 'show':
    sys.exit(99)
path = sys.argv[2]
if not os.stat(path).st_mode & 0o400:
    os.kill(os.getpid(), signal.SIGKILL)  # SIGKILL: no macOS crash report or "quit unexpectedly" alert
with open(path, 'rb') as profile:
    kind = profile.read().split(b'|')[0].decode()
if kind == 'good':
    print('stdout noise that must be discarded')
    sys.exit(0)
template, status = json.loads({table!r})[kind]
sys.stderr.buffer.write(template.format(p=path).encode())
sys.stderr.buffer.flush()
if status < 0:
    os.kill(os.getpid(), -status)
sys.exit(status)
"""
CARGO_STUB = """#!/bin/sh
echo "$*" >> "$CARGO_LOG"
case "$*" in *--html*) kind=html;; *--json*) kind=json;; *) kind=summary; echo summary-line;; esac
[ "$kind" = "$CARGO_FAIL" ] && exit 7
exit 0
"""


def reports_step():
    """The coverage job's Reports step, parsed from nightly.yml."""
    return step_named(workflow('nightly.yml'), 'Reports')


def reports_commands():
    """(owner-read fix, profile precheck, report commands), each read from the step itself."""
    lines = command_lines(reports_step())
    fixes = [line for line in lines if line.startswith('find ') and '*.profraw' in line]
    prechecks = [line for line in lines if 'scripts/ci/set_aside_profiles.py' in line]
    reports = [line for line in lines if line.startswith('cargo llvm-cov report')]
    assert len(fixes) == 1 and len(prechecks) == 1 and len(reports) == 3, lines
    return fixes[0], prechecks[0], reports


def report_script():
    return ''.join(line + '\n' for line in reports_commands()[2])


class plz5_CoverageProfiles(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.dir = Path(temp.name).resolve()
        previous = os.getcwd()
        os.chdir(self.dir)
        self.addCleanup(os.chdir, previous)
        self.root = Path(PROFILE_ROOT)
        self.root.mkdir(parents=True)
        self.work = self.dir / 'runner-temp'
        self.work.mkdir()
        self.bin = self.dir / 'bin'
        self.bin.mkdir()
        self.profdata = self.bin / 'llvm-profdata'
        self.profdata.write_text(STUB_SOURCE.format(exe=sys.executable, table=json.dumps(STUB_TABLE)))
        self.profdata.chmod(0o755)
        cargo = self.bin / 'cargo'
        cargo.write_text(CARGO_STUB)
        cargo.chmod(0o755)
        self.stub_log = self.dir / 'stub.log'
        self.cargo_log = self.dir / 'cargo.log'
        env = mock.patch.dict(os.environ, {'STUB_LOG': str(self.stub_log), 'CARGO_LOG': str(self.cargo_log)})
        env.start()
        self.addCleanup(env.stop)

    def profile(self, relative, content, mode=None):
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content)
        if mode is not None:
            path.chmod(mode)
        return path

    def run_precheck(self):
        out = io.StringIO()
        with redirect_stdout(out):
            count = SET_ASIDE.set_aside_profiles(self.root, self.profdata, self.work)
        return count, out.getvalue()

    def run_reports(self, fail=''):
        env = dict(os.environ, PATH=str(self.bin) + os.pathsep + os.environ['PATH'], CARGO_FAIL=fail)
        return subprocess.run(['bash', '-e', '-o', 'pipefail', '-c', report_script()], env=env,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, cwd=self.dir)

    def checked_paths(self):
        if not self.stub_log.exists():
            return []
        return [json.loads(line)[1] for line in self.stub_log.read_text().splitlines()]

    def cargo_calls(self):
        return self.cargo_log.read_text().splitlines() if self.cargo_log.exists() else []

    def expected_calls(self, count):
        return ['llvm-cov report --summary-only', 'llvm-cov report --html --output-dir coverage-html',
                'llvm-cov report --json --summary-only --output-path coverage-summary.json'][:count]

    def set_aside_dirs(self):
        return sorted(self.work.iterdir())

    def check_then_report(self):
        """What the step does: reports run only when the precheck succeeds (set -e)."""
        try:
            count, out = self.run_precheck()
        except (SET_ASIDE.ProfileCheckFailed, OSError):
            return None
        return count, out, self.run_reports()

    def refused(self, kind, content=b'x'):
        path = self.profile('only.profraw', kind.encode() + b'|' + content)
        template, status = STUB_TABLE[kind]
        stderr = io.BytesIO()
        fake = mock.Mock(buffer=stderr)
        with mock.patch.object(sys, 'stderr', fake):
            with self.assertRaises(SET_ASIDE.ProfileCheckFailed) as caught:
                self.run_precheck()
        self.assertEqual(caught.exception.status, status if status > 0 else 1)
        self.assertEqual(stderr.getvalue(), template.format(p=str(path)).encode())
        self.assertTrue(path.exists())
        self.assertEqual(self.set_aside_dirs(), [])
        return path

    def test_corrupt_headers_are_set_aside(self):
        self.profile('a/x.profraw', b'corrupt|first bytes \x00\xff')
        self.profile('b c/x.profraw', b'corrupt|second bytes')
        odd = 'tab\there\né.profraw'
        self.profile(odd, b'corrupt|third')
        good = self.profile('ok.profraw', b'good|valid')
        self.profile('a/notes.txt', b'not a profile')
        (self.dir / 'elsewhere').mkdir()
        self.profile('../../elsewhere/y.profraw', b'corrupt|outside the tree')
        (self.root / 'link').symlink_to(self.dir / 'elsewhere', target_is_directory=True)
        result = self.check_then_report()
        self.assertIsNotNone(result)
        count, out, reports = result
        self.assertEqual(count, 4)
        self.assertEqual(self.checked_paths(), [
            str(self.root / 'a/x.profraw'), str(self.root / 'b c/x.profraw'),
            str(good), str(self.root / odd)])
        (kept,) = self.set_aside_dirs()
        self.assertRegex(kept.name, r'^rdy-profraw\.')
        moves = [('a/x.profraw', b'corrupt|first bytes \x00\xff'), ('b c/x.profraw', b'corrupt|second bytes'),
                 (odd, b'corrupt|third')]
        expected = ''
        for relative, content in moves:
            source, destination = self.root / relative, kept / 'rejected' / relative
            self.assertFalse(source.exists())
            self.assertEqual(destination.read_bytes(), content)
            expected += ('coverage: set aside corrupt-header profile: %s -> %s\n'
                         % (json.dumps(str(source)), json.dumps(str(destination))))
        self.assertEqual(out, expected)
        self.assertTrue(out.isascii() and out.count('\n') == 3)
        self.assertEqual(len({kept / 'rejected' / r for r, _ in moves}), 3)
        self.assertEqual(good.read_bytes(), b'good|valid')
        self.assertTrue((self.dir / 'elsewhere/y.profraw').exists())
        self.assertEqual(reports.returncode, 0, reports.stderr)
        self.assertEqual(self.cargo_calls(), self.expected_calls(3))

    def test_empty_profiles_are_left_for_the_merge(self):
        empty = self.profile('empty.profraw', b'')
        good = self.profile('sub/ok.profraw', b'good|valid')
        result = self.check_then_report()
        self.assertIsNotNone(result)
        count, out, reports = result
        self.assertEqual(count, 1)
        self.assertEqual(self.checked_paths(), [str(good)])
        self.assertTrue(empty.exists())
        self.assertEqual(empty.read_bytes(), b'')
        self.assertEqual(out, '')
        self.assertEqual(self.set_aside_dirs(), [])
        self.assertEqual(reports.returncode, 0, reports.stderr)
        self.assertEqual(self.cargo_calls(), self.expected_calls(3))

    def test_owner_read_fix_keeps_valid_profiles(self):
        write_only = self.profile('w.profraw', b'good|valid', 0o200)
        group_other = self.profile('d/g.profraw', b'good|valid', 0o066)
        chmod = subprocess.run(['bash', '-e', '-o', 'pipefail', '-c', reports_commands()[0]],
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE, cwd=self.dir)
        self.assertEqual(chmod.returncode, 0, chmod.stderr)
        result = self.check_then_report()
        self.assertIsNotNone(result)
        count, out, reports = result
        self.assertEqual(count, 2)
        self.assertEqual(out, '')
        for path in (write_only, group_other):
            self.assertEqual(path.read_bytes(), b'good|valid')
        self.assertEqual(self.checked_paths(), [str(group_other), str(write_only)])
        self.assertEqual(reports.returncode, 0, reports.stderr)
        self.assertEqual(self.cargo_calls(), self.expected_calls(3))

    def test_other_check_failures_stay_fatal(self):
        for kind in STUB_TABLE:
            if kind == 'corrupt':
                continue
            with self.subTest(kind=kind):
                path = self.refused(kind)
                self.assertIsNone(self.check_then_report_after_refusal())
                path.unlink()
                self.stub_log.unlink()
        self.assertEqual(self.cargo_calls(), [])

    def check_then_report_after_refusal(self):
        with redirect_stdout(io.StringIO()), mock.patch.object(sys, 'stderr', mock.Mock(buffer=io.BytesIO())):
            return self.check_then_report()

    def test_environment_and_tree_failures_stay_fatal(self):
        good = self.profile('ok.profraw', b'good|valid')
        with self.assertRaises(OSError):
            SET_ASIDE.set_aside_profiles(self.root, self.bin / 'missing-profdata', self.work)
        with self.assertRaises(OSError):
            SET_ASIDE.set_aside_profiles(self.dir / 'no-such-root', self.profdata, self.work)
        (self.root / 'dangling.profraw').symlink_to(self.dir / 'nowhere')
        with self.assertRaises(OSError):
            self.run_precheck()
        (self.root / 'dangling.profraw').unlink()
        locked = self.root / 'locked'
        locked.mkdir()
        if os.geteuid() != 0:  # root reads any directory
            locked.chmod(0)
            with self.assertRaises(OSError):
                self.run_precheck()
            locked.chmod(0o700)
        locked.rmdir()
        self.assertTrue(good.exists())
        self.assertEqual(self.cargo_calls(), [])

    def test_unstattable_entries_stay_fatal(self):
        # A readable but non-searchable directory lists its entries but refuses to stat them.
        if os.geteuid() == 0:  # root stats anything
            self.skipTest('root can stat any entry')
        nested = self.profile('nested/deep.profraw', b'good|valid')
        self.root.chmod(0o400)
        self.addCleanup(self.root.chmod, 0o700)
        with self.assertRaises(OSError):
            self.run_precheck()
        self.assertIsNone(self.check_then_report())
        self.assertEqual(self.checked_paths(), [])
        self.assertEqual(self.cargo_calls(), [])
        self.root.chmod(0o700)
        self.assertEqual(nested.read_bytes(), b'good|valid')

    def test_unmovable_profiles_stay_fatal(self):
        bad = self.profile('d/bad.profraw', b'corrupt|bytes')
        with self.assertRaises(OSError):
            SET_ASIDE.set_aside_profiles(self.root, self.profdata, self.dir / 'no-such-work-root')
        self.assertTrue(bad.exists())
        taken = self.work / 'prepared'
        (taken / 'rejected/d').mkdir(parents=True)
        (taken / 'rejected/d/bad.profraw').write_bytes(b'earlier')
        out = io.StringIO()
        with mock.patch.object(SET_ASIDE.tempfile, 'mkdtemp', return_value=str(taken)):
            with redirect_stdout(out), self.assertRaises(OSError):
                SET_ASIDE.set_aside_profiles(self.root, self.profdata, self.work)
        self.assertEqual(out.getvalue(), '')
        self.assertEqual(bad.read_bytes(), b'corrupt|bytes')
        self.assertEqual((taken / 'rejected/d/bad.profraw').read_bytes(), b'earlier')
        with mock.patch.object(SET_ASIDE.os, 'rename', side_effect=OSError('rename refused')):
            with redirect_stdout(out), self.assertRaises(OSError):
                self.run_precheck()
        self.assertEqual(out.getvalue(), '')
        self.assertEqual(bad.read_bytes(), b'corrupt|bytes')

    def run_main(self, argv=('set_aside_profiles.py',), env=None, runs=(), check=None):
        out, err = io.StringIO(), mock.Mock(buffer=io.BytesIO())
        err.write = lambda text: err.buffer.write(text.encode())
        err.flush = lambda: None
        calls = []
        pending = list(runs)

        def fake_run(args, **kwargs):
            calls.append(list(args))
            item = pending.pop(0)
            if isinstance(item, BaseException):
                raise item
            return subprocess.CompletedProcess(args, item[0], item[1], item[2])
        environment = {'RUNNER_TEMP': str(self.work)} if env is None else env
        patches = [mock.patch.object(sys, 'argv', list(argv)), mock.patch.object(sys, 'stderr', err),
                   mock.patch.dict(os.environ, environment), mock.patch.object(SET_ASIDE.subprocess, 'run', fake_run)]
        if env is not None:
            os.environ.pop('RUNNER_TEMP', None)
        if check is not None:
            patches.append(mock.patch.object(SET_ASIDE, 'set_aside_profiles', check))
        with redirect_stdout(out):
            for patch in patches:
                patch.start()
            try:
                status = SET_ASIDE.main()
            finally:
                for patch in reversed(patches):
                    patch.stop()
        return status, out.getvalue(), err.buffer.getvalue().decode(), calls

    def test_main_texts_and_arguments(self):
        status, out, err, calls = self.run_main(argv=('set_aside_profiles.py', 'extra'))
        self.assertEqual((status, out, err, calls), (1, '', 'coverage: expected no arguments\n', []))
        status, out, err, calls = self.run_main(env={})
        self.assertEqual((status, out, err, calls), (1, '', 'coverage: RUNNER_TEMP is not set\n', []))
        status, out, err, calls = self.run_main(runs=[(2, '', 'rustc exploded\n')])
        self.assertEqual((status, out, err), (1, '', 'rustc exploded\n'))
        self.assertEqual(calls, [['rustc', '--print', 'sysroot']])
        status, out, err, calls = self.run_main(runs=[(0, '/sys\n', ''), (3, '', 'no version\n')])
        self.assertEqual((status, err), (1, 'no version\n'))
        status, out, err, calls = self.run_main(runs=[(0, '/sys\n', ''), (0, 'rustc 1.99.0\nrelease: 1.99.0\n', '')])
        self.assertEqual((status, out, err), (1, '', 'coverage: rustc did not report a host\n'))
        status, out, err, calls = self.run_main(runs=[OSError('rustc: not found')])
        self.assertEqual((status, out, err), (1, '', 'rustc: not found\n'))
        seen = []

        def check(root, profdata, work):
            seen.append((root, profdata, work))
            return 5
        versions = (0, 'rustc 1.99.0\nhost: aarch64-apple-darwin\nrelease: 1.99.0\n', '')
        status, out, err, calls = self.run_main(runs=[(0, '/sys root\n', ''), versions], check=check)
        self.assertEqual((status, out, err), (0, '', ''))
        self.assertEqual(calls, [['rustc', '--print', 'sysroot'], ['rustc', '-vV']])
        self.assertEqual(seen, [(Path('target/llvm-cov-target'),
                                 Path('/sys root/lib/rustlib/aarch64-apple-darwin/bin/llvm-profdata'),
                                 self.work)])

        def refuse(root, profdata, work):
            raise SET_ASIDE.ProfileCheckFailed(3)

        def fail(root, profdata, work):
            raise PermissionError(13, 'Permission denied', 'x.profraw')
        status, out, err, calls = self.run_main(runs=[(0, '/s\n', ''), versions], check=refuse)
        self.assertEqual((status, out, err), (3, '', ''))
        status, out, err, calls = self.run_main(runs=[(0, '/s\n', ''), versions], check=fail)
        self.assertEqual((status, out, err), (1, '', "[Errno 13] Permission denied: 'x.profraw'\n"))

    def test_merge_failures_stay_fatal(self):
        self.profile('ok.profraw', b'good|valid')
        for fail, calls in [('summary', 1), ('html', 2), ('json', 3)]:
            with self.subTest(fail=fail):
                self.cargo_log.unlink(missing_ok=True)
                count, out = self.run_precheck()
                self.assertEqual((count, out), (1, ''))
                reports = self.run_reports(fail)
                self.assertEqual(reports.returncode, 7)
                self.assertEqual(self.cargo_calls(), self.expected_calls(calls))
            self.stub_log.unlink()

    def test_empty_and_all_corrupt_input_still_reach_the_first_report(self):
        count, out = self.run_precheck()
        self.assertEqual((count, out), (0, ''))
        reports = self.run_reports('summary')
        self.assertEqual(reports.returncode, 7)
        self.assertEqual(self.cargo_calls(), self.expected_calls(1))
        self.cargo_log.unlink()
        self.profile('a/1.profraw', b'corrupt|1')
        self.profile('b/1.profraw', b'corrupt|2')
        count, out = self.run_precheck()
        self.assertEqual(count, 2)
        self.assertEqual(out.count('\n'), 2)
        reports = self.run_reports('summary')
        self.assertEqual(reports.returncode, 7)
        self.assertEqual(self.cargo_calls(), self.expected_calls(1))


class ReportsStepPolicy(unittest.TestCase):
    """What the coverage Reports step must do, read from the parsed workflow."""

    def test_reports_run_after_failed_tests_and_stop_at_the_first_error(self):
        step = reports_step()
        self.assertEqual(step['if'], 'always()')
        self.assertEqual(command_lines(step)[0], 'set -euo pipefail')

    def test_owner_read_fix_then_precheck_then_every_report(self):
        fix, precheck, reports = reports_commands()
        lines = command_lines(reports_step())
        self.assertLess(lines.index(fix), lines.index(precheck))
        for report in reports:
            self.assertLess(lines.index(precheck), lines.index(report))
        self.assertIn('target/llvm-cov-target', fix)
        self.assertIn('chmod u+r', fix)
        self.assertEqual(precheck, 'python3 scripts/ci/set_aside_profiles.py')

    def test_reports_are_uploaded_even_when_the_job_failed(self):
        doc = workflow('nightly.yml')
        steps = steps_of(doc, 'coverage')
        upload = steps[steps.index(reports_step()) + 1]
        self.assertTrue(upload['uses'].startswith('actions/upload-artifact@'))
        self.assertEqual(upload['if'], 'always()')
        self.assertEqual(sorted(upload['with']['path'].split()),
                         ['coverage-html', 'coverage-summary.json', 'coverage-summary.txt'])


@unittest.skipIf(hasattr(os, 'geteuid') and os.geteuid() == 0,
                 'root reads any file; the owner-read fix is for a standard account')
class ReportsStepStandardAccount(unittest.TestCase):
    """The real Reports step, from nightly.yml, run in a bash under the current standard account.

    Only llvm-profdata, rustc and cargo are stand-ins. Everything else runs for real: bash, find,
    chmod, python3 and scripts/ci/set_aside_profiles.py, on files with real modes.
    """

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.dir = Path(temp.name).resolve()
        self.repo = self.dir / 'repo'
        (self.repo / 'scripts/ci').mkdir(parents=True)
        shutil.copy(ROOT / 'scripts/ci/set_aside_profiles.py', self.repo / 'scripts/ci')
        self.root = self.repo / PROFILE_ROOT
        self.root.mkdir(parents=True)
        self.work = self.dir / 'runner-temp'
        self.work.mkdir()
        self.summary = self.dir / 'summary.md'
        self.bin = self.dir / 'bin'
        self.bin.mkdir()
        sysroot = self.dir / 'sysroot'
        profdata = sysroot / 'lib/rustlib/stub-host/bin/llvm-profdata'
        profdata.parent.mkdir(parents=True)
        profdata.write_text(STUB_SOURCE.format(exe=sys.executable, table=json.dumps(STUB_TABLE)))
        profdata.chmod(0o755)
        shutil.copy(FIXTURES / 'coverage_stubs/rustc', self.bin / 'rustc')
        (self.bin / 'cargo').write_text(CARGO_STUB)
        (self.bin / 'cargo').chmod(0o755)
        self.cargo_log = self.dir / 'cargo.log'
        self.stub_log = self.dir / 'stub.log'
        self.env = dict(
            os.environ, PATH=str(self.bin) + os.pathsep + os.environ['PATH'], RUNNER_TEMP=str(self.work),
            GITHUB_STEP_SUMMARY=str(self.summary), STUB_SYSROOT=str(sysroot), STUB_LOG=str(self.stub_log),
            CARGO_LOG=str(self.cargo_log), CARGO_FAIL='')

    def profile(self, relative, content, mode):
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content)
        path.chmod(mode)
        return path

    def run_step(self, script=None, **env):
        script = reports_step()['run'] if script is None else script
        return subprocess.run(['bash', '-c', script], cwd=self.repo, env=dict(self.env, **env),
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def cargo_calls(self):
        return self.cargo_log.read_text().splitlines() if self.cargo_log.exists() else []

    def test_restricted_valid_profiles_survive_and_a_corrupt_one_is_set_aside(self):
        write_only = self.profile('w.profraw', b'good|1', 0o200)
        group_other = self.profile('d/g.profraw', b'good|2', 0o066)
        plain = self.profile('p.profraw', b'good|3', 0o600)
        empty = self.profile('e.profraw', b'', 0o600)
        corrupt = self.profile('c.profraw', b'corrupt|4', 0o600)
        done = self.run_step()
        self.assertEqual(done.returncode, 0, done.stderr)
        for path, content in ((write_only, b'good|1'), (group_other, b'good|2'), (plain, b'good|3')):
            self.assertEqual(path.read_bytes(), content)
        self.assertTrue(empty.exists())
        self.assertFalse(corrupt.exists())
        self.assertEqual(len(list(self.work.glob('rdy-profraw.*/rejected/c.profraw'))), 1)
        self.assertIn('set aside corrupt-header profile', done.stdout)
        self.assertEqual(len(self.cargo_calls()), 3)
        self.assertIn('## Coverage', self.summary.read_text())

    def test_without_the_owner_read_fix_a_restricted_profile_stops_the_step(self):
        self.profile('w.profraw', b'good|1', 0o200)
        fix = reports_commands()[0]
        script = '\n'.join(line for line in reports_step()['run'].splitlines() if line.strip() != fix)
        self.assertNotEqual(script, reports_step()['run'])
        done = self.run_step(script)
        self.assertNotEqual(done.returncode, 0)
        self.assertEqual(self.cargo_calls(), [])

    def test_other_check_errors_and_report_errors_fail_the_step(self):
        self.profile('bad.profraw', b'body|1', 0o600)
        done = self.run_step()
        self.assertEqual(done.returncode, 1)
        self.assertEqual(self.cargo_calls(), [])
        (self.root / 'bad.profraw').unlink()
        self.profile('ok.profraw', b'good|1', 0o200)
        for fail, calls in (('summary', 1), ('html', 2), ('json', 3)):
            with self.subTest(fail=fail):
                self.cargo_log.unlink(missing_ok=True)
                done = self.run_step(CARGO_FAIL=fail)
                self.assertEqual(done.returncode, 7)
                self.assertEqual(len(self.cargo_calls()), calls)


class CodeqlConfig(unittest.TestCase):
    CONFIG = ROOT / '.github/codeql/codeql-config.yml'

    def config(self):
        return yaml.safe_load(self.CONFIG.read_text())

    def ignored(self):
        return self.config()['paths-ignore']

    def test_codeql_ignores_exactly_the_tests_folders(self):
        self.assertEqual(self.ignored(), ['crates/*/tests/**'])
        crates = sorted(path.name for path in (ROOT / 'crates').iterdir() if path.is_dir())
        self.assertTrue(crates)
        for crate in crates:
            self.assertTrue(any(glob_matches(g, f'crates/{crate}/tests/a/b.rs') for g in self.ignored()), crate)

    def test_codeql_never_ignores_src(self):
        crates = sorted(path.name for path in (ROOT / 'crates').iterdir() if path.is_dir())
        for crate in crates:
            for path in (f'crates/{crate}/src/lib.rs', f'crates/{crate}/src/tests/mod.rs',
                         f'crates/{crate}/build.rs'):
                self.assertFalse(any(glob_matches(g, path) for g in self.ignored()), path)
        # no `paths:` allow-list narrows the scan to a subset of the product code
        self.assertNotIn('paths', self.config())

    def test_security_workflow_codeql_init_uses_the_config(self):
        inits = uses_steps(workflow('security.yml'), 'github/codeql-action/init')
        self.assertEqual(len(inits), 1)
        config_file = ROOT / inits[0]['with']['config-file']
        self.assertEqual(config_file.resolve(), self.CONFIG.resolve())


class WindowsScriptPolicy(unittest.TestCase):
    """Source checks for the Windows gate scripts.

    These stay as source checks: the scripts need Windows, and pwsh is not available on the
    machines that run these tests. The workflow side of each rule is in PlatformWorkflowPolicy.
    """

    def test_wx34_windows_runs_the_full_fast_gate(self):
        gate = (ROOT / 'scripts/ci/windows_gate.ps1').read_text()
        inner = (ROOT / 'scripts/ci/windows_gate_inner.ps1').read_text()
        self.assertIn('cargo qa --skip-perf --require-all', inner)
        self.assertIn('cargo qa --tier release --platform-tier windows --budget-secs $BudgetSecs --require-all', inner)
        self.assertIn('cargo qa --tier nightly --skip-perf --require-all', inner)
        self.assertIn("[ValidateSet('release', 'nightly')][string]$Mode = ''", inner)
        # the mode and the clock reach the account as checked arguments, never as free text
        self.assertIn("$env:RDY_GATE_MODE -notin @('release', 'nightly')", gate)
        self.assertIn("$env:RDY_GATE_BUDGET_SECS -notmatch '^[1-9][0-9]{0,5}$'", gate)
        self.assertIn('cargo fetch --locked', inner)
        # an ordinary account, a private checkout, cache and profile; the credential is for this run only
        self.assertIn('New-LocalUser', gate)
        self.assertIn('Start-Process', gate)
        self.assertIn('-Credential', gate)
        self.assertIn('-LoadUserProfile', gate)
        self.assertIn('::add-mask::', gate)
        self.assertIn('RandomNumberGenerator', gate)
        self.assertIn('CARGO_HOME', gate)
        self.assertIn('RUSTUP_HOME', gate)
        self.assertIn('Remove-LocalUser', (ROOT / 'scripts/ci/windows_gate_cleanup.ps1').read_text())
        self.assertIn('IsInRole', inner)
        self.assertIn('CARGO_NET_OFFLINE', inner)
        # the password never reaches the environment, a file or the step output
        for line in gate.splitlines():
            if 'password' in line.lower():
                self.assertNotIn('GITHUB_ENV', line)
                self.assertNotIn('Out-File', line)
                self.assertNotIn('Write-Host', line)

    def test_wx34_windows_gate_quotes_paths_with_spaces(self):
        # Start-Process joins ArgumentList without quoting; C:\Program Files\Git must stay one argument
        gate = (ROOT / 'scripts/ci/windows_gate.ps1').read_text()
        start = gate.index('$arguments = @(')
        block = gate[start:gate.index('Start-Process', start)]
        self.assertIn('function Quote-Arg', gate)
        for name in ('$inner', '$work', '$cargoHome', '$rustupHome', '$node', '$git'):
            self.assertIn(f'(Quote-Arg {name})', block)

    def test_wx34_windows_account_has_private_temp_and_profile_paths(self):
        gate = (ROOT / 'scripts/ci/windows_gate.ps1').read_text()
        inner = (ROOT / 'scripts/ci/windows_gate_inner.ps1').read_text()
        for name in ('TEMP', 'TMP', 'APPDATA', 'LOCALAPPDATA'):
            self.assertRegex(inner, rf'\$env:{name} = ')
        self.assertIn('(Quote-Arg $home_)', gate)
        self.assertIn('[string]$PrivateHome', inner)
        self.assertIn('/inheritance:r', gate)
        self.assertIn("'/setowner', $account", gate)
        # the paths are set before the first build command
        self.assertLess(inner.index('$env:LOCALAPPDATA'), inner.index('cargo fetch'))

    def test_wx35_private_home_acl_order_keeps_the_folder_reachable(self):
        # Run 4a2db5cf: inheritance was removed after the account took ownership, so the folder had an
        # empty DACL and the administrator's grant failed ("C:\\rdy-ci\\home: Access is denied."); /C hid
        # the failure and the linker hit LNK1104. Grant first, then drop inheritance, then hand over.
        gate = (ROOT / 'scripts/ci/windows_gate.ps1').read_text()
        lines = [l for l in gate.splitlines() if 'icacls' in l and '$home_' in l]
        grant = next(i for i, l in enumerate(lines) if '/grant:r' in l)
        strip = next(i for i, l in enumerate(lines) if '/inheritance:r' in l)
        owner = next(i for i, l in enumerate(lines) if '/setowner' in l)
        self.assertLess(grant, strip)
        self.assertLess(strip, owner)
        for sid in ('${account}:(OI)(CI)F', '*S-1-5-32-544:(OI)(CI)F', '*S-1-5-18:(OI)(CI)F'):
            self.assertIn(sid, lines[grant])
        for line in lines:
            self.assertNotIn("'/C'", line)
        # the account proves it can create and delete a file in its TEMP before the first build
        inner = (ROOT / 'scripts/ci/windows_gate_inner.ps1').read_text()
        probe = inner.index('New-Item -ItemType File')
        self.assertLess(inner.index('$env:TMP = '), probe)
        self.assertLess(probe, inner.index('Remove-Item'))
        self.assertLess(inner.index('Remove-Item'), inner.index('cargo fetch'))

    def test_windows_report_names_failing_rows(self):
        self.assertIn('| FAIL', (ROOT / 'scripts/ci/windows_report.ps1').read_text())

    def test_windows_ci_root_is_on_the_drive_with_most_free_space(self):
        # Run 42959710193: the gate filled C: (os error 112 in about 60 tests). The root goes on the
        # fixed NTFS drive with the most free space, and every later step reads RDY_CI_ROOT.
        gate = (ROOT / 'scripts/ci/windows_gate.ps1').read_text()
        self.assertIn("Win32_LogicalDisk -Filter 'DriveType = 3'", gate)
        self.assertIn("$_.FileSystem -eq 'NTFS'", gate)
        self.assertIn('Sort-Object -Property FreeSpace -Descending', gate)
        self.assertIn('"RDY_CI_ROOT=$root"', gate)
        self.assertLess(gate.index('RDY_CI_ROOT=$root'), gate.index('New-LocalUser'))
        for path in ('.github/workflows/gate.yml', '.github/workflows/release-candidate.yml',
                     '.github/workflows/release-build.yml', 'scripts/ci/windows_gate_inner.ps1', 'scripts/ci/windows_report.ps1',
                     'scripts/ci/windows_gate_cleanup.ps1', 'scripts/ci/windows_disk_report.ps1'):
            text = (ROOT / path).read_text()
            self.assertNotIn('C:\\rdy-ci', text, path)
            self.assertNotIn('C:/rdy-ci', text, path)
        self.assertEqual(gate.count("'rdy-ci'"), 2)

    def test_windows_ci_root_acl_does_not_depend_on_the_drive(self):
        # The root's ACL is set, not inherited from whichever drive holds it: the account, the
        # administrators and SYSTEM only. Grant first, then drop inheritance (wx35 order); no /C.
        gate = (ROOT / 'scripts/ci/windows_gate.ps1').read_text()
        self.assertIn('foreach ($r in $roots) {', gate)
        lines = [l for l in gate.splitlines() if 'icacls' in l and '@($r,' in l]
        grant = next(i for i, l in enumerate(lines) if '/grant:r' in l)
        strip = next(i for i, l in enumerate(lines) if '/inheritance:r' in l)
        self.assertLess(grant, strip)
        for sid in ('${account}:(OI)(CI)F', '*S-1-5-32-544:(OI)(CI)F', '*S-1-5-18:(OI)(CI)F'):
            self.assertIn(sid, lines[grant])
        for line in lines:
            self.assertNotIn("'/C'", line)
        self.assertLess(gate.index('New-LocalUser'), gate.index("icacls' @($r,"))
        self.assertLess(gate.index("icacls' @($r,"), gate.index('robocopy'))
        # the private home and work folder steps are unchanged
        self.assertIn("Invoke-Native 'icacls' @($home_, '/inheritance:r', '/Q')", gate)
        self.assertIn("Invoke-Native 'icacls' @($dir, '/setowner', $account, '/T', '/C', '/Q')", gate)

    def test_windows_ci_root_has_8dot3_short_names(self):
        # Run 42982134149: the hosted D: has 8.3 names off (C: has them on), so wx24, wx25b and ain4
        # saw no short spelling. The gate turns them on for the chosen volume before the root
        # exists, proves it with a probe folder, and else keeps the private home on the system drive.
        gate = (ROOT / 'scripts/ci/windows_gate.ps1').read_text()
        enable = gate.index('fsutil 8dot3name set $volume 0')
        self.assertLess(gate.index('$volume = $drive.DeviceID'), enable)
        self.assertLess(enable, gate.index('New-Item -ItemType Directory -Force -Path $root'))
        self.assertIn('fsutil 8dot3name set 2', gate)
        self.assertIn('.ShortPath', gate)
        self.assertLess(gate.index('$shortNames = Test-ShortNames $root'), gate.index("$home_ = Join-Path $homeRoot 'home'"))
        self.assertIn("$homeRoot = Join-Path ($env:SystemDrive + '\\') 'rdy-ci'", gate)
        self.assertNotIn("$work = Join-Path $homeRoot", gate)
        self.assertIn("$cargoHome = Join-Path $root 'cargo'", gate)
        self.assertIn("$rustupHome = Join-Path $root 'rustup'", gate)
        report = (ROOT / 'scripts/ci/windows_disk_report.ps1').read_text()
        self.assertIn('fsutil 8dot3name query', report)
        self.assertIn('[string]$HomeRoot = $Root', report)
        self.assertEqual(gate.count('-HomeRoot $homeRoot -Label'), 3)

    def test_windows_gate_prints_disk_reports(self):
        # A disk report at the start, every 15 minutes while the gate runs, and at the end with the
        # largest leftovers in home\temp, so a full disk can be read from the job log.
        gate = (ROOT / 'scripts/ci/windows_gate.ps1').read_text()
        report = (ROOT / 'scripts/ci/windows_disk_report.ps1').read_text()
        self.assertIn("Join-Path $PSScriptRoot 'windows_disk_report.ps1'", gate)
        start = gate.index("-Label 'start'")
        during = gate.index("-Label 'during the gate'")
        end = gate.index("-Label 'end' -Leftovers")
        self.assertLess(start, gate.index('$process = Start-Process'))
        self.assertLess(gate.index('$process = Start-Process'), during)
        self.assertLess(during, end)
        self.assertIn('WaitForExit(900000)', gate)
        self.assertNotIn('-Wait -PassThru', gate)
        self.assertIn('$null = $process.Handle', gate)
        self.assertLess(gate.index('$status = $process.ExitCode'), end)
        for word in ('DriveType = 3', 'FreeSpace', "'work\\target'", "'home\\temp'", "'cargo'",
                     "'rustup'", '[switch]$Leftovers'):
            self.assertIn(word, report)
        self.assertTrue(report.rstrip().endswith('exit 0'))

    def test_wx34_windows_failures_propagate_and_publish_counts(self):
        scripts = [(ROOT / 'scripts/ci' / n).read_text() for n in (
            'windows_gate.ps1', 'windows_gate_inner.ps1', 'windows_gate_cleanup.ps1', 'windows_report.ps1')]
        for script in scripts[:2]:
            self.assertIn('$ErrorActionPreference', script)
            self.assertIn('LASTEXITCODE', script)
        self.assertIn('ExitCode', scripts[0])
        self.assertIn('exit $', scripts[1])
        self.assertIn('GITHUB_STEP_SUMMARY', scripts[3])
        self.assertIn('Failing in', scripts[3])
        for word in ('passed', 'failed', 'skipped', 'ignored'):
            self.assertIn(word, scripts[3])


GATE_TARGETS = {'linux': 'x86_64-unknown-linux-gnu', 'macos': 'aarch64-apple-darwin',
                'windows': 'x86_64-pc-windows-msvc'}
GATE_HOSTED = {'linux': 'ubuntu-26.04', 'macos': 'macos-26', 'windows': 'windows-2025'}


def load_gate_build():
    """The gate's launch helper (scripts/ci/gate_build.py), loaded as a module."""
    spec = importlib.util.spec_from_file_location('gate_build', ROOT / 'scripts/ci/gate_build.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class GateWorkflowPolicy(unittest.TestCase):
    """What .github/workflows/gate.yml must do (the release gate, plan Task 6), read from the parsed workflow."""

    def setUp(self):
        self.doc = workflow('gate.yml')
        self.jobs = self.doc['jobs']

    def runs(self, job):
        return [step['run'] for step in self.jobs[job]['steps'] if 'run' in step]

    def test_push_to_a_release_branch_or_a_manual_run_only(self):
        on = triggers(self.doc)
        self.assertEqual(sorted(on), ['push', 'workflow_dispatch'])
        self.assertEqual(on['push'], {'branches': ['rel/**']})
        self.assertEqual(on['workflow_dispatch'], {'inputs': {'hosted': {
            'description': 'Prove the workflow on GitHub-hosted runners (never release evidence)',
            'type': 'boolean', 'default': False}}})
        self.assertEqual(self.doc['concurrency'], {'group': 'rdy-core-gate-${{ github.ref }}',
                                                   'cancel-in-progress': False})

    def test_three_jobs_on_our_machines_with_the_gate_line_as_their_limit(self):
        self.assertEqual(sorted(self.jobs), sorted(GATE_TARGETS))
        for name, job in self.jobs.items():
            with self.subTest(job=name):
                # Linux runs on a machine of its own; the build servers share one host with other gates.
                group = 'rdy-core-gate' if name == 'linux' else 'rdy-gate'
                labels = '\"' + group + '\",\"' + name + '\"'
                self.assertEqual(job['runs-on'], "${{ inputs.hosted && '" + GATE_HOSTED[name]
                                 + "' || fromJSON('[\"self-hosted\"," + labels + "]') }}")
                # A push (release evidence) gets a 45-minute hang guard and a gate clock with a 1080-second
                # target and a 2400-second ceiling; the budget job, not these limits, checks the release
                # time. Only a manual hosted proof run gets more; gate_budget.py never reads it as evidence.
                self.assertEqual(job['timeout-minutes'], '${{ inputs.hosted && 90 || 45 }}')
                self.assertEqual(job['env']['GATE_BUDGET_SECS'], "${{ inputs.hosted && '5100' || '1080' }}")
                self.assertEqual(job['env']['GATE_CEILING_SECS'], "${{ inputs.hosted && '5100' || '2400' }}")
                self.assertEqual(job['permissions'], {'contents': 'read'})
                self.assertNotIn('environment', job)
                self.assertNotIn('needs', job)
                self.assertNotIn('continue-on-error', job)
                for step in job['steps']:
                    self.assertNotIn('continue-on-error', step)
        self.assertEqual(self.doc['permissions'], {})
        text = (WORKFLOWS / 'gate.yml').read_text()
        for word in ('secrets.', 'id-token', 'github.token', 'pull_request'):
            self.assertNotIn(word, text)
        labels = yaml.safe_load((ROOT / 'scripts/ci/actionlint.yaml').read_text())['self-hosted-runner']['labels']
        self.assertEqual(labels, ['ubuntu-26.04', 'rdy-gate', 'rdy-bench', 'rdy-core-gate'])

    def test_hosted_proof_runs_are_never_release_evidence(self):
        spec = importlib.util.spec_from_file_location('gate_budget', ROOT / 'scripts/release/gate_budget.py')
        budget = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(budget)
        self.assertEqual(budget.GATE_WORKFLOW, 'gate.yml')
        self.assertEqual(budget.GATE_EVENT, 'push')

    def test_every_gate_run_is_the_release_tier_on_the_gate_clock(self):
        clock = {'linux': 'cargo qa --tier release --budget-secs "$GATE_BUDGET_SECS" --ceiling-secs "$GATE_CEILING_SECS" '
                          '--require-all --tmp-root "$GATE_TMP"',
                 'macos': 'cargo qa --tier release --budget-secs "$GATE_BUDGET_SECS" --ceiling-secs "$GATE_CEILING_SECS" '
                          '--require-all '
                          '--tmp-root "$GATE_TMP"',
                 'windows': 'cargo qa --tier release --platform-tier windows --budget-secs $env:GATE_BUDGET_SECS '
                            '--ceiling-secs $env:GATE_CEILING_SECS --require-all --tmp-root $env:GATE_TMP'}
        for name in self.jobs:
            with self.subTest(job=name):
                gate = [step for step in self.jobs[name]['steps'] if step.get('id') == 'gate']
                self.assertEqual(len(gate), 1)
                self.assertIn(clock[name], gate[0]['run'])
                self.assertEqual(gate[0]['env'], {'CARGO_NET_OFFLINE': 'true'})
                lines = [line for run in self.runs(name) for line in run.splitlines() if 'cargo qa' in line]
                self.assertEqual(len(lines), 2, lines)
                for line in lines:
                    self.assertIn('--tier release', line)
                    self.assertIn('--budget-secs', line)
                    self.assertIn('--ceiling-secs', line)
                    self.assertIn('--require-all', line)
                    self.assertIn('--tmp-root', line)
                    for word in ('--local', '--skip-perf', '--deep', '--only', '--focus'):
                        self.assertNotIn(word, line)
                # One retry of the failed binaries, in the time left on the same clock.
                retry = step_named({'jobs': {name: self.jobs[name]}}, 'Retry failed binaries once')
                self.assertIn('--retry-failed target', retry['run'])
                self.assertRegex(retry['run'], r'GATE_CEILING_SECS.*GATE_START')
                self.assertIn("steps.gate.outputs.status != '0'", retry['if'])
        # The hosted Windows proof runs the same tier through the standard-account script.
        hosted = step_named(self.doc, 'Hosted proof under a standard account (Windows tier)')
        self.assertEqual(hosted['if'], '${{ inputs.hosted }}')
        self.assertEqual(hosted['env'], {'RDY_QA_HOSTED_CI': '1', 'RDY_GATE_MODE': 'release',
                                         'RDY_GATE_BUDGET_SECS': '${{ env.GATE_BUDGET_SECS }}'})
        self.assertIn('./scripts/ci/windows_gate.ps1', hosted['run'])

    def test_r59022_gate_retry_passes_the_flake_links(self):
        """A push run has no inputs: each job's retry step reads the repository variable and passes
        `--flake-links` only when it is set."""
        for name in self.jobs:
            with self.subTest(job=name):
                retry = step_named({'jobs': {name: self.jobs[name]}}, 'Retry failed binaries once')
                self.assertEqual(retry['env'], {'CARGO_NET_OFFLINE': 'true',
                                                'GATE_FLAKE_LINKS': '${{ vars.RDY_GATE_FLAKE_LINKS }}'})
                lines = [line for line in retry['run'].splitlines() if 'cargo qa' in line]
                self.assertEqual(len(lines), 1, lines)
                if name == 'windows':
                    # the flag joins the argument array only when the value is not empty
                    self.assertIn("if ($env:GATE_FLAKE_LINKS) { $flake = @('--flake-links', $env:GATE_FLAKE_LINKS) }",
                                  retry['run'])
                    self.assertIn('$flake = @()', retry['run'])
                    self.assertTrue(lines[0].endswith('--retry-failed target\\qa\\report.json @flake'), lines[0])
                else:
                    self.assertTrue(lines[0].endswith('--retry-failed target/qa/report.json '
                                                      '${GATE_FLAKE_LINKS:+--flake-links "$GATE_FLAKE_LINKS"}'),
                                    lines[0])
                # no other step knows of it
                for step in self.jobs[name]['steps']:
                    if step is not retry:
                        self.assertNotIn('FLAKE_LINKS', json.dumps(step))
        # a push run: no new trigger, no input beyond the hosted proof's
        on = triggers(self.doc)
        self.assertEqual(sorted(on), ['push', 'workflow_dispatch'])
        self.assertEqual(sorted(on['workflow_dispatch']['inputs']), ['hosted'])
        self.assertNotIn('RDY_GATE_FLAKE_LINKS', json.dumps(on))

    def test_test_files_go_to_a_ram_disk_or_tmpfs_that_is_removed(self):
        linux = ' '.join(self.runs('linux'))
        self.assertIn('dir="/tmp/rdy-gate-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT"', linux)
        mac = ' '.join(self.runs('macos'))
        self.assertIn('hdiutil attach -nomount ram://16777216', mac)
        self.assertIn('diskutil erasevolume APFS', mac)
        self.assertNotIn('HFS', mac.replace('never HFS+', ''))
        for name, step in (('linux', 'Remove the temp root'), ('macos', 'Remove the RAM disk'),
                           ('windows', 'Remove the temp root')):
            removal = step_named({'jobs': {name: self.jobs[name]}}, step)
            self.assertTrue(removal['if'].startswith('always()'), name)

    def test_r690g_release_test_inventory_is_unchanged(self):
        # The gate selects the same tests in the same profile, with the same tiers, prerequisites
        # and retry; the candidate runs none of them. A later launch at the same commit may reuse
        # a passing verified target; the first launch at a new commit still builds cold.
        self.assertIsNotNone(tomllib, TOML_MISSING)
        config = tomllib.loads((ROOT / '.cargo/config.toml').read_text())
        self.assertEqual(config['alias'], {'qa': 'run -p rdy-qa --features gate-graph --profile gate --bin qa-gate --'})
        self.assertEqual(tomllib.loads((ROOT / 'Cargo.toml').read_text())['profile']['gate'], {
            'inherits': 'release', 'opt-level': 1, 'codegen-units': 256, 'debug': False, 'incremental': False,
            'debug-assertions': True, 'overflow-checks': True})
        steps = (ROOT / 'crates/rdy-qa/src/gate_steps.rs').read_text()
        self.assertIn('pub const BUILD_STEP: &str = "cargo test --workspace --profile gate --no-run";', steps)
        for name, job in self.jobs.items():
            with self.subTest(job=name):
                lines = [line.strip() for run in self.runs(name) for line in run.splitlines() if 'cargo qa' in line]
                self.assertEqual(len(lines), 2, lines)
                for line in lines:
                    self.assertEqual('--platform-tier windows' in line, name == 'windows', line)
                    for word in ('--exclude', '--skip', '--ignored', '--include-ignored', '--tier nightly',
                                 '--tier fast', '--no-fail-fast'):
                        self.assertNotIn(word, line)
                self.assertEqual(job['env']['CARGO_INCREMENTAL'], '0')
                step_named({'jobs': {name: job}}, 'Scratch home')
                self.assertNotIn('CARGO_TARGET_DIR', json.dumps(job))
                for line in lines:
                    self.assertIn('scripts/ci/gate_build.py --target-dir ', line)
                self.assertEqual([s['run'] for s in job['steps'] if s.get('name') == 'Locked dependencies'],
                                 ['cargo fetch --locked'])
        gate = (WORKFLOWS / 'gate.yml').read_text()
        candidate = (WORKFLOWS / 'release-candidate.yml').read_text()
        builds = (WORKFLOWS / 'release-build.yml').read_text()
        for word in ('actions/cache', 'sccache', 'RUSTC_WRAPPER', 'rustc-wrapper'):
            self.assertNotIn(word, gate, word)
            self.assertNotIn(word, candidate, word)
            self.assertNotIn(word, builds, word)
        # no test moved into the candidate or the builds: the candidate reads the gate's counts and runs no test
        for word in ('cargo test', 'cargo qa', 'nextest', '--no-run'):
            self.assertNotIn(word, candidate, word)
            self.assertNotIn(word, builds, word)

    def test_only_the_three_warm_gate_calls_prune_warm_targets(self):
        """Linux, macOS and the self-hosted Windows gate opt in to the bounded warm-target cleanup; the retries
        and the hosted Windows proof do not."""
        for name, job in self.jobs.items():
            with self.subTest(job=name):
                for step in job['steps']:
                    run = step.get('run', '')
                    calls = [line for line in run.splitlines() if 'gate_build.py' in line and 'cargo qa' in line]
                    if step.get('name') in ('Release gate', 'Release gate (Windows tier)'):
                        [call] = calls
                        self.assertIn('--target-dir ', call)
                        self.assertRegex(call, r'--target-dir \S+ --prune-warm-targets --warm-job-target cargo qa ')
                    else:
                        for call in calls:
                            self.assertNotIn('--prune-warm-targets', call)
                    if step.get('name') == 'Retry failed binaries once':
                        self.assertNotIn('--prune-warm-targets', run)
        windows = self.jobs['windows']
        self.assertEqual(windows['steps'][[s.get('name') for s in windows['steps']].index(
            'Release gate (Windows tier)')]['if'], '${{ !inputs.hosted }}')
        text = (WORKFLOWS / 'gate.yml').read_text()
        self.assertEqual(text.count('--prune-warm-targets'), 3)
        inner = (ROOT / 'scripts/ci/windows_gate_inner.ps1').read_text()
        self.assertNotIn('--prune-warm-targets', inner)

    def test_r700g_capacity_log_keeps_status(self):
        """The Windows gate step samples CPU, memory, the paging file and the disk queue once a second in a
        background job beside the gate, stops and removes the job in `finally`, prints the summary of the
        whole gate and of the test pool, and keeps the gate's own status. Synthetic samples drive the
        summary; no test asserts a time."""
        gate = step_named({'jobs': {'windows': self.jobs['windows']}}, 'Release gate (Windows tier)')
        lines = [line.strip() for line in gate['run'].splitlines()]

        def at(text):
            [i] = [i for i, line in enumerate(lines) if line.startswith(text)]
            return i

        sampler, launch = at('$sampler = Start-Job '), at('python -B scripts/ci/gate_build.py --target-dir $target --prune-warm-targets --warm-job-target cargo qa ')
        # a launch that never reports a status is a failure
        self.assertLess(at('$status = 1'), launch)
        self.assertEqual(lines[launch + 1], '$status = $LASTEXITCODE')
        cleanup = [at('} finally {'), at('Stop-Job -Job $sampler'), at('Remove-Job -Job $sampler -Force'),
                   at('python -B scripts/ci/gate_build.py capacity-summary --samples $samples --pool '
                      'target\\qa\\pool-interval.json --report target\\qa\\report.json --out target\\qa\\capacity.json'),
                   at('Add-Content -Path $env:GITHUB_OUTPUT -Value "status=$status"')]
        self.assertLess(sampler, launch)
        self.assertEqual(sorted(cleanup), cleanup)
        self.assertLess(launch, cleanup[0])
        self.assertEqual(lines[-1], 'exit 0')
        self.assertIn('if ($sampler) {', lines[cleanup[0] + 1])
        for word in ('Get-CimInstance Win32_OperatingSystem', 'TotalVisibleMemorySize', 'FreePhysicalMemory',
                     'GetSystemTimes', '$all - $idle',
                     "Win32_PerfFormattedData_PerfOS_PagingFile -Filter \"Name='_Total'\"",
                     "Win32_PerfFormattedData_PerfDisk_PhysicalDisk -Filter \"Name='_Total'\"",
                     'Start-Sleep -Seconds 1', 'Win32_ComputerSystem', 'NumberOfLogicalProcessors', '$env:GITHUB_SHA'):
            self.assertIn(word, gate['run'], word)
        helper = load_gate_build()
        self.assertIn("-Value '%s'" % ','.join(helper.SAMPLE_COLUMNS), gate['run'])
        # only the first launch samples: the retry is no capacity proof, and the other jobs run no sampler
        for name, job in self.jobs.items():
            for step in job['steps']:
                if step is not gate:
                    self.assertNotIn('Start-Job', step.get('run', ''), (name, step.get('name')))
        upload = step_named({'jobs': {'windows': self.jobs['windows']}}, 'Upload the qa report')
        for path in ('target/qa/capacity.json', 'target/qa/capacity-samples.csv', 'target/qa/pool-interval.json'):
            self.assertIn(path, upload['with']['path'])

        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            samples, pool, report, out = (tmp / 'samples.csv', tmp / 'pool.json', tmp / 'report.json',
                                          tmp / 'qa' / 'capacity.json')
            rows = [','.join(helper.SAMPLE_COLUMNS)]
            for t in range(100, 110):
                rows.append('%d,%d,%d,%d,%d,%d,%d,' % (t, 10 * (t - 99), 1000 + t, 4000, 3000 - t, t - 90, t % 3))
            rows.append('110,,,,,,,Get-CimInstance failed')
            rows.append('111,x,1,2,3,4,5,')
            samples.write_text('\n'.join(rows) + '\n')
            pool.write_text(json.dumps({'start_unix': 103, 'end_unix': 106.5, 'secs': 3.5, 'binaries': 58,
                                        'heavy_cap': 2}))
            report.write_text(json.dumps({'timing': {'binaries': [['rdy-qa/test/io', 172.5],
                                                                  ['rdy-store/test/durability', 300.0],
                                                                  ['rdy-qa/test/io_more', 160.0]]}}))
            text, data = helper.capacity_summary(str(samples), str(pool), str(report))
            self.assertEqual(data['gate']['samples'], 10)
            self.assertEqual((data['gate']['cpu_mean_percent'], data['gate']['cpu_peak_percent']), (55.0, 100.0))
            self.assertEqual((data['gate']['memory_peak_used_bytes'], data['gate']['memory_total_bytes']), (1109, 4000))
            self.assertEqual(data['gate']['memory_min_available_bytes'], 2891)
            self.assertEqual((data['gate']['pagefile_peak_percent'], data['gate']['disk_queue_peak']), (19.0, 2.0))
            # the pool's samples are the ones inside its interval: 103 to 106
            self.assertEqual(data['pool']['samples'], 4)
            self.assertEqual((data['pool']['cpu_mean_percent'], data['pool']['cpu_peak_percent']), (55.0, 70.0))
            self.assertEqual(data['heavy_areas'], {'rdy-qa/test/io': 172.5, 'rdy-qa/test/io_more': 160.0})
            self.assertEqual(len(data['failures']), 2, data['failures'])
            self.assertIn('line 12: Get-CimInstance failed', data['failures'])
            self.assertTrue(text)
            self.assertTrue(all(line.startswith('capacity: ') for line in text))
            self.assertIn('capacity: test pool 3.5 s, 58 binaries, 2 rdy-qa areas at once', text)
            self.assertTrue(text[-1].startswith('capacity: 2 sampling failures\n  line 12: '), text[-1])
            # a sampler whose CPU, paging file and disk counters read empty still reports memory; the
            # missing counters are named once each, not once per row
            rows = [','.join(helper.SAMPLE_COLUMNS)]
            for t in range(100, 110):
                rows.append('%d,,%d,4000,%d,,,' % (t, 1000 + t, 3000 - t))
            nocpu = tmp / 'nocpu.csv'
            nocpu.write_text('\n'.join(rows) + '\n')
            text, data = helper.capacity_summary(str(nocpu), str(pool), None)
            self.assertEqual(data['gate']['samples'], 10)
            self.assertEqual((data['gate']['cpu_mean_percent'], data['gate']['cpu_peak_percent']), (None, None))
            self.assertEqual((data['gate']['memory_peak_used_bytes'], data['gate']['memory_min_available_bytes']),
                             (1109, 2891))
            self.assertEqual(data['pool']['samples'], 4)
            self.assertEqual(data['failures'], ['10 of 10 samples have no cpu_percent',
                                                '10 of 10 samples have no pagefile_percent',
                                                '10 of 10 samples have no disk_queue'])
            self.assertTrue(text[0].startswith('capacity: whole gate: 10 samples, CPU unknown, memory peak 1109 '),
                            text[0])
            self.assertTrue(text[-1].startswith('capacity: 3 sampling failures\n  10 of 10 samples have no cpu'),
                            text[-1])
            # missing samples and a missing pool are named, never an empty summary or an exception
            text, data = helper.capacity_summary(str(tmp / 'none.csv'), str(tmp / 'none.json'), None)
            self.assertEqual((data['gate'], data['pool']), (None, None))
            self.assertIn('capacity: whole gate: no samples', text)
            self.assertEqual(len(data['failures']), 2, data['failures'])
            # the command always exits 0, so the step's status stays the gate's
            for args in (['--samples', str(samples), '--pool', str(pool), '--report', str(report), '--out', str(out)],
                         ['--samples', str(tmp / 'none.csv'), '--pool', str(tmp / 'none.json')]):
                done = subprocess.run([sys.executable, '-B', str(ROOT / 'scripts/ci/gate_build.py'),
                                       'capacity-summary'] + args, capture_output=True, text=True)
                self.assertEqual(done.returncode, 0, done.stderr)
                self.assertIn('capacity: whole gate: ', done.stdout)
            self.assertEqual(json.loads(out.read_text())['pool']['samples'], 4)

    def test_clean_checkout_scratch_home_and_kept_target(self):
        for name, job in self.jobs.items():
            with self.subTest(job=name):
                checkouts = [step for step in job['steps'] if str(step.get('uses', '')).startswith('actions/checkout@')]
                self.assertEqual(len(checkouts), 1)
                self.assertEqual(checkouts[0]['with'], {'persist-credentials': False})
                home = step_named({'jobs': {name: job}}, 'Scratch home')
                self.assertNotIn('env', home)
                self.assertNotIn('runner.workspace', home['run'])
                # no kept target: each job's first launch makes a new empty one under RUNNER_TEMP, and its one
                # retry reuses only that job's target, through the helper's checked mode (scripts/ci/gate_build.py)
                self.assertNotIn('CARGO_TARGET_DIR', home['run'])
                self.assertNotIn('gate-target', json.dumps(job))
                for step in job['steps']:
                    if 'cargo qa' in step.get('run', ''):
                        self.assertIn('gate_build.py --target-dir', step['run'])
                        if step.get('name') == 'Retry failed binaries once':
                            self.assertRegex(step['run'], r'--target-dir "?\$(env:)?GATE_TARGET"? --retry-job-target ')
                            self.assertNotIn('RUNNER_TEMP', step['run'])
                        else:
                            self.assertRegex(step['run'], r'CARGO_HOME.*gate-build-')
                            self.assertNotIn('--retry-job-target', step['run'])
                            self.assertRegex(step['run'], r'GATE_TARGET=\$target')
                self.assertIn('HOME=', home['run'])
                self.assertLess(job['steps'].index(home), job['steps'].index(checkouts[0]))
                for step in job['steps']:
                    if 'uses' in step:
                        self.assertRegex(step['uses'], r'@[0-9a-f]{40}$')

    def test_counts_and_reports_are_uploaded_for_the_candidate(self):
        for name, job in self.jobs.items():
            with self.subTest(job=name):
                target = GATE_TARGETS[name]
                steps = job['steps']
                counts = step_named({'jobs': {name: job}}, 'Fast gate counts')
                self.assertIn('scripts/release/candidate.py gate-counts --report', counts['run'])
                self.assertRegex(counts['run'], r'--commit \$(env:)?GITHUB_SHA|--commit "\$GITHUB_SHA"')
                self.assertNotIn('if', counts)
                uploads = [step for step in steps if str(step.get('uses', '')).startswith('actions/upload-artifact@')]
                self.assertEqual([u['with']['name'] for u in uploads],
                                 ['fast-gate-' + target, 'qa-report-' + target + '-a${{ github.run_attempt }}'])
                fast, report = uploads
                self.assertLess(steps.index(counts), steps.index(fast))
                self.assertNotIn('if', fast)
                self.assertEqual(fast['with']['path'], '${{ runner.temp }}/fast-gate.json')
                self.assertEqual(fast['with']['if-no-files-found'], 'error')
                self.assertIs(fast['with']['overwrite'], True)
                self.assertEqual(report['if'], 'always()')

    def test_security_runs_on_the_release_branch_too(self):
        on = triggers(workflow('security.yml'))
        self.assertEqual(on['push']['branches'], ['main', 'rel/**'])


def workflow_on(name):
    """The parsed `on:` block of a workflow (PyYAML reads the key `on` as True)."""
    doc = workflow(name)
    return doc, triggers(doc)


class CiSplit(unittest.TestCase):
    """ci.yml holds the cheap checks of a PR and of main; what runs at night is in nightly.yml."""

    def test_ci_runs_on_prs_and_main_only(self):
        doc, on = workflow_on('ci.yml')
        self.assertEqual(sorted(on), ['pull_request', 'push', 'workflow_dispatch'])
        self.assertEqual(on['push']['branches'], ['main'])
        self.assertEqual(on['pull_request'], {'branches': ['main']})
        self.assertEqual(doc['concurrency']['group'], 'ci-${{ github.event.pull_request.number || github.ref }}')

    def test_ci_runs_the_control_tests_and_core_ci_only(self):
        # The test suite runs in gate.yml and nightly.yml. The release evidence reads `Core CI` here and the
        # release gate's Linux job in gate.yml (scripts/release/evidence.py SECURITY_JOBS).
        doc, _ = workflow_on('ci.yml')
        self.assertEqual(sorted(doc['jobs']), ['policy-tests', 'required'])
        required = doc['jobs']['required']
        self.assertEqual((required['name'], required['if'], required['needs']), ('Core CI', 'always()', ['policy-tests']))
        self.assertIn("assert set(results) == {'policy-tests'}", required['steps'][0]['run'])
        text = (WORKFLOWS / 'ci.yml').read_text()
        for word in ('schedule', 'labeled', 'issues: write', 'cargo qa'):
            self.assertNotIn(word, text)
        self.assertEqual(doc['permissions'], {})

    def test_a_pull_request_runs_the_test_hygiene_check(self):
        doc, _ = workflow_on('ci.yml')
        steps = doc['jobs']['policy-tests']['steps']
        names = [step.get('name') for step in steps]
        step = step_named(doc, 'Test hygiene')
        self.assertEqual(step['if'], "github.event_name == 'pull_request'")
        # directly after the checkout, so before the control tests
        index = names.index('Test hygiene')
        self.assertEqual(index, 1)
        self.assertLess(index, names.index('CI control tests'))
        checkout = steps[index - 1]
        self.assertTrue(checkout['uses'].startswith('actions/checkout@'))
        # the first parent of the merge commit of a pull request is its base
        self.assertEqual(checkout['with']['fetch-depth'], 2)
        self.assertEqual(step['env'], {'RDY_TEST_HYGIENE_BASE': 'HEAD^1'})
        self.assertEqual(command_lines(step), [
            'rustup toolchain install 1.99.0 --profile minimal',
            'rustc --edition 2024 -o "$RUNNER_TEMP/test-hygiene" scripts/ci/test_hygiene.rs',
            '"$RUNNER_TEMP/test-hygiene"'])

    def test_the_evidence_reads_the_gate_linux_job_by_its_name(self):
        spec = importlib.util.spec_from_file_location('eligibility', ROOT / 'scripts/release/eligibility.py')
        sys.path.insert(0, str(ROOT / 'scripts/release'))
        self.addCleanup(sys.path.remove, str(ROOT / 'scripts/release'))
        elig = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(elig)
        gate = workflow('gate.yml')['jobs']['linux']['name']
        self.assertEqual(elig.SECURITY_WORKFLOWS[gate], '.github/workflows/gate.yml')
        self.assertEqual(elig.security_events('.github/workflows/gate.yml'), ('push',))
        self.assertEqual(workflow('ci.yml')['jobs']['required']['name'], 'Core CI')
        self.assertEqual(elig.SECURITY_WORKFLOWS['Core CI'], '.github/workflows/ci.yml')
        # Every required job outside the CodeQL matrix is a job name of its own workflow.
        for name, path in elig.SECURITY_WORKFLOWS.items():
            if not name.startswith('CodeQL ('):
                names = [job.get('name') for job in workflow(Path(path).name)['jobs'].values()]
                self.assertIn(name, names)


class TestHygieneProgram(unittest.TestCase):
    """scripts/ci/test_hygiene.rs, built by rustc and run on a small temporary repository."""
    TEST_FILE = 'crates/x/tests/t.rs'
    BEFORE = 'fn t() {\n}\n'
    SLEEP = '    std::thread::sleep(d);\n'

    @classmethod
    def setUpClass(cls):
        rustc = shutil.which('rustc')
        if rustc is None:
            if os.environ.get('GITHUB_ACTIONS') == 'true':
                raise AssertionError('rustc is not on PATH')
            raise unittest.SkipTest('rustc is not on PATH')
        temp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(temp.cleanup)
        cls.program = Path(temp.name) / 'test-hygiene'
        # from the repository root, so that rust-toolchain.toml picks the compiler
        built = subprocess.run(
            [rustc, '--edition', '2024', '-o', str(cls.program), 'scripts/ci/test_hygiene.rs'],
            cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        assert built.returncode == 0, built.stderr

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.repo = Path(temp.name)
        # no identity, setting or variable of the caller's git reaches the temporary repository
        self.env = {key: value for key, value in os.environ.items()
                    if not key.startswith('GIT_') and key != 'RDY_TEST_HYGIENE_BASE'}
        self.env.update(GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL=os.devnull,
                        GIT_AUTHOR_NAME='test', GIT_AUTHOR_EMAIL='test@example.invalid',
                        GIT_COMMITTER_NAME='test', GIT_COMMITTER_EMAIL='test@example.invalid')
        self.git('init', '-q')

    def git(self, *args):
        subprocess.run(['git', *args], cwd=self.repo, env=self.env, check=True, stdout=subprocess.PIPE,
                       stderr=subprocess.PIPE, text=True)

    def commit(self, text):
        path = self.repo / self.TEST_FILE
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        self.git('add', '-A')
        self.git('commit', '-q', '-m', 'a commit')

    def check(self, before, after, base='HEAD^1'):
        self.commit(before)
        self.commit(after)
        return subprocess.run([str(self.program)], cwd=self.repo, env=dict(self.env, RDY_TEST_HYGIENE_BASE=base),
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def test_an_added_sleep_is_refused_with_its_file_and_line(self):
        done = self.check(self.BEFORE, 'fn t() {\n' + self.SLEEP + '}\n')
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        self.assertIn(f'test hygiene: {self.TEST_FILE}:2: wait: ', done.stdout)

    def test_an_allow_comment_with_a_reason_passes(self):
        allow = '    // test-hygiene: allow wait the child cannot be observed\n'
        done = self.check(self.BEFORE, 'fn t() {\n' + allow + self.SLEEP + '}\n')
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn(f'{self.TEST_FILE}:3: allowed wait', done.stderr)

    def test_an_added_chosen_port_is_refused(self):
        done = self.check(self.BEFORE, 'fn t() {\n    let a = "127.0.0.1:8080";\n}\n')
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        self.assertIn(f'test hygiene: {self.TEST_FILE}:2: port: ', done.stdout)

    def test_a_sleep_from_before_the_change_passes(self):
        before = 'fn t() {\n' + self.SLEEP + '}\n'
        done = self.check(before, before + 'fn u() {}\n')
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn('test hygiene: passed (1 changed test files', done.stdout)

    def test_a_base_that_does_not_exist_is_not_a_pass(self):
        done = self.check(self.BEFORE, self.BEFORE + 'fn u() {}\n', base='no-such-base')
        self.assertEqual(done.returncode, 2, done.stdout + done.stderr)
        self.assertIn('could not read the changes', done.stderr)
        self.assertNotIn('passed', done.stdout)


NIGHTLY_JOBS = {
    'own': (180, None),
    'own-windows': (240, ['self-hosted', 'rdy-gate', 'windows']),
    'hosted-macos': (180, 'macos-26'),
    'hosted-windows': (300, 'windows-2025'),
    'bench': (240, ['self-hosted', 'rdy-bench']),
    'holdout-shadow-linux': (120, ['self-hosted', 'rdy-core-gate', 'linux']),
    'holdout-shadow-windows': (120, ['self-hosted', 'rdy-gate', 'windows']),
    'coverage': (180, 'ubuntu-24.04'),
    'report': (5, 'ubuntu-24.04'),
}


class NightlyPolicy(unittest.TestCase):
    """The nightly run: what no release reads, once a day on main, with one issue for a red night."""

    def setUp(self):
        self.doc, self.on = workflow_on('nightly.yml')
        self.text = (WORKFLOWS / 'nightly.yml').read_text()

    def test_triggers_and_concurrency(self):
        self.assertEqual(self.on, {'schedule': [{'cron': '17 3 * * *'}], 'workflow_dispatch': None})
        self.assertEqual(self.doc['concurrency'], {'group': 'rdy-core-nightly', 'cancel-in-progress': True})
        self.assertEqual(self.doc['permissions'], {})

    def test_jobs_runners_and_limits(self):
        jobs = self.doc['jobs']
        self.assertEqual(sorted(jobs), sorted(NIGHTLY_JOBS))
        for name, (minutes, runs_on) in NIGHTLY_JOBS.items():
            self.assertEqual(jobs[name]['timeout-minutes'], minutes, name)
            if runs_on is not None:
                self.assertEqual(jobs[name]['runs-on'], runs_on, name)
        own = jobs['own']
        # Linux on core's own machine (rdy-core-gate), as gate.yml; the build servers are rdyhub's.
        self.assertEqual(own['runs-on'], ['self-hosted', '${{ matrix.group }}', '${{ matrix.os }}'])
        self.assertEqual(own['strategy'], {'fail-fast': False, 'matrix': {'include': [
            {'os': 'linux', 'group': 'rdy-core-gate'}, {'os': 'macos', 'group': 'rdy-gate'}]}})

    def test_only_the_report_job_writes_and_no_job_holds_a_secret(self):
        for name, job in self.doc['jobs'].items():
            expected = {'issues': 'write'} if name == 'report' else {'contents': 'read'}
            self.assertEqual(job['permissions'], expected, name)
            self.assertNotIn('environment', job, name)
        for word in ('secrets.', 'id-token', 'vars.'):
            self.assertNotIn(word, self.text)

    def test_whole_suite_lines(self):
        lines = [line.strip() for line in self.text.splitlines() if 'cargo qa' in line]
        suite = 'run: cargo qa --tier nightly --skip-perf --require-all'
        # the bench's deep gate runs in the shell that holds the bench lock, with that descriptor closed for it
        self.assertEqual(lines, [suite, suite, suite, 'cargo qa --deep --require-all 9>&-'])
        # The nightly run meets the real disk: no RAM disk and no budget.
        code = '\n'.join(line for line in self.text.splitlines() if not line.lstrip().startswith('#'))
        for word in ('--tmp-root', '--budget-secs', '/dev/shm', 'hdiutil', 'RDY_GATE_BUDGET_SECS'):
            self.assertNotIn(word, code)
        hosted = step_named({'jobs': {'w': self.doc['jobs']['hosted-windows']}},
                            'Whole suite under a standard account')
        self.assertEqual(hosted['run'], './scripts/ci/windows_gate.ps1')
        self.assertEqual(hosted['env'], {'RDY_QA_HOSTED_CI': '1', 'RDY_GATE_MODE': 'nightly'})
        cleanup = self.doc['jobs']['hosted-windows']['steps'][-1]
        self.assertEqual((cleanup['if'], cleanup['run']), ('always()', './scripts/ci/windows_gate_cleanup.ps1'))

    def test_own_machines_keep_their_own_target_and_a_scratch_home(self):
        for name in ('own', 'own-windows'):
            text = json.dumps(self.doc['jobs'][name])
            self.assertIn('nightly-target', text, name)
            self.assertNotIn('gate-target', text, name)
            self.assertIn('home', text, name)

    def test_every_suite_job_uploads_its_report_under_one_prefix(self):
        for name, job in self.doc['jobs'].items():
            if name in ('coverage', 'report'):
                continue
            uploads = [s for s in job['steps'] if str(s.get('uses', '')).startswith('actions/upload-artifact@')]
            self.assertEqual(len(uploads), 1, name)
            self.assertEqual(uploads[0]['if'], 'always()', name)
            self.assertTrue(uploads[0]['with']['name'].startswith('qa-report-nightly-'), name)

    def test_one_report_job_opens_one_issue_for_a_red_night(self):
        report = self.doc['jobs']['report']
        self.assertEqual(report['needs'], sorted(set(NIGHTLY_JOBS) - {'report'}, key=list(NIGHTLY_JOBS).index))
        self.assertEqual(report['if'], 'always()')
        download, issue = report['steps']
        self.assertEqual(download['with']['pattern'], 'qa-report-nightly-*')
        self.assertEqual(issue['env']['GH_TOKEN'], '${{ github.token }}')
        self.assertEqual(issue['env']['RESULTS'], '${{ toJSON(needs) }}')
        self.assertIn("'gh', 'issue', 'create'", issue['run'])
        self.assertEqual(self.text.count('gh issue create') + self.text.count("'gh', 'issue', 'create'"), 1)

    HOLDOUT_COMMAND = 'cargo test -p rdy-qa --features holdout-tests --test holdout -- --test-threads 1'

    def test_holdout_jobs_are_shadow_and_read_only(self):
        jobs = self.doc['jobs']
        self.assertEqual(sorted(name for name, job in jobs.items() if 'continue-on-error' in job),
                         ['holdout-shadow-linux', 'holdout-shadow-windows'])
        for os_name in ('linux', 'windows'):
            job = jobs['holdout-shadow-' + os_name]
            self.assertIs(job['continue-on-error'], True)
            self.assertEqual(job['permissions'], {'contents': 'read'})
            self.assertNotIn('perf', job['name'].lower())
            # a scratch home and a target of its own, never the gate's or the nightly suite's
            text = json.dumps(job)
            for word in ('HOME=', 'RUNNER_TEMP', 'CARGO_TARGET_DIR=', 'holdout-target'):
                self.assertIn(word, text, os_name)
            for word in ('nightly-target', 'gate-target'):
                self.assertNotIn(word, text, os_name)
            step = step_named({'jobs': {'h': job}}, 'Holdout scenarios')
            self.assertIn(self.HOLDOUT_COMMAND, step['run'])
            self.assertNotIn('continue-on-error', step)
            uploads = [s for s in job['steps'] if str(s.get('uses', '')).startswith('actions/upload-artifact@')]
            self.assertEqual(len(uploads), 1, os_name)
            self.assertEqual(uploads[0]['if'], 'always()')
            self.assertEqual(uploads[0]['with']['name'], 'qa-report-nightly-holdout-' + os_name)
            self.assertEqual(uploads[0]['with']['path'], '${{ runner.temp }}/holdout.log')
        self.assertIn('powershell', jobs['holdout-shadow-windows']['steps'][-2]['shell'])

    def test_holdout_jobs_build_the_cli_the_scenarios_start(self):
        # A scenario starts the `rdy` beside the test binary's profile folder, and `cargo test -p
        # rdy-qa` never builds it: each job builds it first, in the same target and debug profile.
        for os_name in ('linux', 'windows'):
            steps = self.doc['jobs']['holdout-shadow-' + os_name]['steps']
            names = [s.get('name') for s in steps]
            self.assertIn('Debug CLI', names, os_name)
            at = names.index('Debug CLI')
            build, run = steps[at], steps[names.index('Holdout scenarios')]
            self.assertEqual(names[at - 1:at + 2], ['Locked dependencies', 'Debug CLI', 'Holdout scenarios'], os_name)
            self.assertEqual(build['run'], 'cargo build --locked -p rdy-cli', os_name)
            # no condition, no pass on failure, and no variable that would move the target or profile
            self.assertEqual(sorted(build), sorted({'name', 'env', 'run'} | ({'shell'} & set(run))), os_name)
            self.assertEqual(build['env'], {'CARGO_NET_OFFLINE': 'true'}, os_name)
            self.assertEqual(run['env'], build['env'], os_name)
            self.assertEqual(build.get('shell'), run.get('shell'), os_name)
            for word in ('--release', '--profile', '--target-dir', 'RDY_BIN'):
                self.assertNotIn(word, build['run'] + run['run'], os_name)

    def test_the_holdout_step_keeps_the_output_and_the_failure(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        (root / 'bin').mkdir()
        (root / 'bin/cargo').write_text('#!/bin/sh\necho "ran $*"\necho to-stderr >&2\nexit 101\n')
        (root / 'bin/cargo').chmod(0o755)
        step = step_named({'jobs': {'h': self.doc['jobs']['holdout-shadow-linux']}}, 'Holdout scenarios')
        env = dict(os.environ, RUNNER_TEMP=str(root), PATH=f'{root / "bin"}{os.pathsep}{os.environ["PATH"]}')
        done = subprocess.run(['bash', '-e', '-c', step['run']], cwd=root, env=env, capture_output=True, text=True)
        self.assertEqual(done.returncode, 101, done.stderr)
        log = (root / 'holdout.log').read_text()
        self.assertIn('ran test -p rdy-qa --features holdout-tests --test holdout -- --test-threads 1', log)
        self.assertIn('to-stderr', log)
        self.assertIn('to-stderr', done.stdout)

    def _report_run(self, results, logs):
        """The report job's script over `results`, with each shadow job's uploaded output in `logs`:
        (the arguments of `gh`, or None, and the run summary)."""
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        for os_name, text in logs.items():
            folder = root / 'reports' / ('qa-report-nightly-holdout-' + os_name)
            folder.mkdir(parents=True)
            (folder / 'holdout.log').write_bytes(text.encode())
        bin_ = root / 'bin'
        bin_.mkdir()
        (bin_ / 'gh').write_text('#!/bin/sh\nprintf \'%s\\n\' "$@" > "$GH_ARGS"\n')
        (bin_ / 'gh').chmod(0o755)
        script = self.doc['jobs']['report']['steps'][1]['run'].split("<<'PY'\n", 1)[1].rsplit('PY', 1)[0]
        env = dict(os.environ, RUNNER_TEMP=str(root), SHA='a' * 40, RUN_URL='https://example.invalid/run',
                   GITHUB_REPOSITORY='o/r', GH_ARGS=str(root / 'args'), GITHUB_STEP_SUMMARY=str(root / 'summary'),
                   RESULTS=json.dumps({name: {'result': result} for name, result in results.items()}),
                   PATH=f'{bin_}{os.pathsep}{os.environ["PATH"]}')
        subprocess.run([sys.executable, '-c', script], env=env, check=True, capture_output=True)
        args = (root / 'args').read_text() if (root / 'args').exists() else None
        summary = (root / 'summary').read_text() if (root / 'summary').exists() else ''
        return args, summary

    @staticmethod
    def _holdout_log(seed, failed):
        """libtest's output with one test thread; the seed lines are direct writes inside a test's line."""
        lines = ['running 3 tests', f'test hold_smoke_seed_replays ... holdout seed {seed}', 'ok']
        lines += [f'test {name} ... FAILED' for name in failed]
        if failed:
            lines += ['', 'failures:', '', f'---- {failed[0]} stdout ----', 'it broke', '', '', 'failures:']
            lines += ['    ' + name for name in failed]
        verdict = 'FAILED' if failed else 'ok'
        lines += ['', f'test result: {verdict}. 1 passed; {len(failed)} failed; 0 ignored; 0 measured', '']
        return '\n'.join(lines)

    def test_shadow_jobs_never_open_the_nightly_issue(self):
        logs = {'linux': self._holdout_log(41, ['hold_crash_one', 'crash::hold_crash_two']),
                'windows': self._holdout_log(42, ['hold_win_three']).replace('\n', '\r\n')}
        # red shadow jobs alone open no issue, and the run summary names their failed scenarios
        args, summary = self._report_run(
            {'own': 'success', 'holdout-shadow-linux': 'failure', 'holdout-shadow-windows': 'cancelled'}, logs)
        self.assertIsNone(args)
        self.assertEqual(summary, '## Holdout (shadow)\n\n'
                         '- holdout-shadow-linux (seed 41): 2 failed\n'
                         '  - crash::hold_crash_two\n  - hold_crash_one\n'
                         '- holdout-shadow-windows (seed 42): 1 failed\n'
                         '  - hold_win_three\n')
        # beside a red job of the suite, the issue names that job and no shadow monitor
        args, summary = self._report_run(
            {'bench': 'failure', 'holdout-shadow-linux': 'failure', 'holdout-shadow-windows': 'failure'}, logs)
        self.assertIn('nightly failed aaaaaaaaaaaa: bench\n', args)
        self.assertNotIn('holdout', args.lower())
        self.assertNotIn('hold_', args)
        self.assertIn('hold_win_three', summary)
        # GitHub may report a `continue-on-error` job as passed: the output is what the list reads.
        # A run with no result line did not finish, and a job with no output says so.
        args, summary = self._report_run(
            {'holdout-shadow-linux': 'success', 'holdout-shadow-windows': 'success'},
            {'linux': 'running 3 tests\ntest hold_lock_four ... holdout seed 7\n'})
        self.assertIsNone(args)
        self.assertIn('- holdout-shadow-linux (seed 7): the run did not finish; last started: hold_lock_four\n',
                      summary)
        self.assertIn('- holdout-shadow-windows: no output was uploaded\n', summary)
        args, summary = self._report_run(
            {'holdout-shadow-linux': 'success'}, {'linux': self._holdout_log(9, [])})
        self.assertIn('- holdout-shadow-linux (seed 9): no failed scenario\n', summary)
        # a night with no shadow job writes no heading
        self.assertEqual(self._report_run({'own': 'success'}, {}), (None, ''))

    def test_coverage_moved_whole_from_ci(self):
        job = self.doc['jobs']['coverage']
        self.assertNotIn('if', job)
        names = [s.get('name') for s in job['steps']]
        self.assertIn('Reports', names)
        self.assertIn('Pinned coverage tool', names)
        self.assertNotIn('Open an issue for a failed nightly run', names)

    def test_report_script_lists_failed_jobs_and_fail_rows(self):
        issue = self.doc['jobs']['report']['steps'][1]
        script = issue['run'].split("<<'PY'\n", 1)[1].rsplit('PY', 1)[0]
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        (root / 'reports/qa-report-nightly-bench').mkdir(parents=True)
        (root / 'reports/qa-report-nightly-bench/report.md').write_text(
            '| a | PASS |\n| perf_x | REGRESSED |\n| b | FAIL |\n')
        bin_ = root / 'bin'
        bin_.mkdir()
        (bin_ / 'gh').write_text('#!/bin/sh\nprintf \'%s\\n\' "$@" > "$GH_ARGS"\n')
        (bin_ / 'gh').chmod(0o755)
        results = {'own': {'result': 'success'}, 'bench': {'result': 'failure'}, 'coverage': {'result': 'skipped'}}
        env = dict(os.environ, RUNNER_TEMP=str(root), RESULTS=json.dumps(results), SHA='a' * 40,
                   RUN_URL='https://example.invalid/run', GITHUB_REPOSITORY='o/r', GH_ARGS=str(root / 'args'),
                   PATH=f'{bin_}{os.pathsep}{os.environ["PATH"]}')
        subprocess.run([sys.executable, '-c', script], env=env, check=True, capture_output=True)
        args = (root / 'args').read_text()
        self.assertIn('nightly failed aaaaaaaaaaaa: bench', args)
        self.assertIn('| perf_x | REGRESSED |', args)
        self.assertIn('| b | FAIL |', args)
        self.assertNotIn('| a | PASS |', args)
        (root / 'args').unlink()
        env['RESULTS'] = json.dumps({'own': {'result': 'success'}})
        subprocess.run([sys.executable, '-c', script], env=env, check=True, capture_output=True)
        self.assertFalse((root / 'args').exists())

    LABELS = ('FAIL', 'REGRESSED', 'OVER CEILING', 'UNBASELINED', 'RECORDED, NOT COMPARED')

    def _nightly_failures(self, report):
        """What the bench's `Failing tests` step prints and the night's issue holds for `report`."""
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        (root / 'target/qa').mkdir(parents=True)
        (root / 'target/qa/report.md').write_text(report)
        step = step_named({'jobs': {'b': self.doc['jobs']['bench']}}, 'Failing tests')
        printed = subprocess.run(['bash', '-e', '-c', step['run']], cwd=root, check=True, capture_output=True,
                                 text=True).stdout
        (root / 'reports/qa-report-nightly-bench').mkdir(parents=True)
        (root / 'reports/qa-report-nightly-bench/report.md').write_text(report)
        bin_ = root / 'bin'
        bin_.mkdir()
        (bin_ / 'gh').write_text('#!/bin/sh\nprintf \'%s\\n\' "$@" > "$GH_ARGS"\n')
        (bin_ / 'gh').chmod(0o755)
        script = self.doc['jobs']['report']['steps'][1]['run'].split("<<'PY'\n", 1)[1].rsplit('PY', 1)[0]
        env = dict(os.environ, RUNNER_TEMP=str(root), RESULTS=json.dumps({'bench': {'result': 'failure'}}),
                   SHA='a' * 40, RUN_URL='https://example.invalid/run', GITHUB_REPOSITORY='o/r',
                   GH_ARGS=str(root / 'args'), PATH=f'{bin_}{os.pathsep}{os.environ["PATH"]}')
        subprocess.run([sys.executable, '-c', script], env=env, check=True, capture_output=True)
        return printed, (root / 'args').read_text()

    def test_r65016_every_failing_label_is_a_failing_row(self):
        rows = [f'| op_{n} | 1.000 | {label} | - |' for n, label in enumerate(self.LABELS)]
        report = '\n'.join(['# rdy QA gate: FAIL', '', '## Perf', '', 'the perf note', '', *rows,
                            '| op_ok | 1.000 | PASS | - |', '| op_new | 1.000 | RECORDED | - |', ''])
        for text in self._nightly_failures(report):
            for row in rows:
                self.assertIn(row, text)
            for absent in ('op_ok', 'op_new', 'the perf note'):
                self.assertNotIn(absent, text)

    def test_r65016_a_failed_report_with_no_failing_row_prints_the_perf_note(self):
        body = ['', '## Perf', '', 'qa-perf exited with exit 1: the reason', 'its second line', '',
                '| Op | Result |', '|---|---|', '| op_ok | PASS |', '', 'The tail note.', '', '## Notes', '']
        for text in self._nightly_failures('\n'.join(['# rdy QA gate: FAIL', *body])):
            self.assertIn('qa-perf exited with exit 1: the reason\nits second line\n', text)
            for absent in ('op_ok', 'The tail note.', '## Notes'):
                self.assertNotIn(absent, text)
        # a passing report has nothing to explain
        passed = '\n'.join(['# rdy QA gate: PASS', *body])
        for text in self._nightly_failures(passed):
            self.assertNotIn('the reason', text)


# The stub cargo of the reduced-tools step: it logs each call with its target, and a build writes the
# tools it names into that target. Each tool is a stub that stages sources and packages a real archive;
# `REDUCED_DIFFER` makes the tools of the no-default-feature build differ in one way.
REDUCED_CARGO = r"""#!/usr/bin/env python3
import json, os, stat, sys
args = sys.argv[1:]
with open(os.environ['CARGO_LOG'], 'a') as log:
    log.write(json.dumps({'args': args, 'target': os.environ.get('CARGO_TARGET_DIR')}) + '\n')
if args[0] == 'tree':
    # the whole graph has rustls through rdy-engine; the direct edges (`--depth 1`) do not
    direct = '--depth' in args
    graph = ['rdy-qa v0.67.0 (/src/crates/rdy-qa)', 'rdy-daemon v0.67.0 (/src/crates/rdy-daemon)',
             'serde v1.0.0' if direct else 'rustls v0.23.46']
    extra = os.environ.get('GRAPH_EXTRA', '')
    if extra and extra.endswith(':direct') == direct:
        graph.append(extra.split(':')[0] + ' v1.0.0')
    print('\n'.join(graph))
    sys.exit(0)
assert args[0] == 'build', args
release = os.path.join(os.environ['CARGO_TARGET_DIR'], 'release')
os.makedirs(release, exist_ok=True)
names = [args[i + 1] for i, a in enumerate(args[:-1]) if a == '--bin']
differ = os.environ.get('REDUCED_DIFFER', '') if '--no-default-features' in args else ''
for name in names:
    path = os.path.join(release, name)
    with open(path, 'w') as tool:
        tool.write('#!/usr/bin/env python3\nDIFFER = %r\nNAME = %r\n' % (differ, name) + TOOL)
    os.chmod(path, 0o755)
""".replace('TOOL)', repr("""
import io, os, sys, tarfile
value = lambda flag: sys.argv[sys.argv.index(flag) + 1]
if NAME == 'qa-release-sources':
    os.mkdir(value('--out'))
    with open(os.path.join(value('--out'), 'imbl-7.0.2.crate'), 'wb') as f:
        f.write(b'other' if DIFFER == 'sources' else b'crate')
    for n in range(1, int(os.environ.get('REDUCED_CRATES', '1'))):
        with open(os.path.join(value('--out'), 'extra-%d.crate' % n), 'wb') as f:
            f.write(b'extra')
    print('sources part' + (' changed' if DIFFER == 'output' else ''))
elif NAME == 'qa-release-package':
    os.mkdir(value('--out'))
    stem = 'rdy-' + value('--version') + '-' + value('--target')
    path = os.path.join(value('--out'), stem + '.tar.gz')
    with tarfile.open(path, 'w:gz') as archive:
        archive.add(value('--binary'), arcname=stem + '/rdy')
        info = tarfile.TarInfo(stem + '/LICENSE-MIT')
        data = b'mit' + (b'!' if DIFFER == 'content' else b'')
        info.size, info.mode = len(data), 0o600 if DIFFER == 'mode' else 0o644
        archive.addfile(info, io.BytesIO(data))
    print(path)
""") + ')')


# A `wc -l < file` that prints the count the way GNU wc (bare) or BSD wc (padded to eight columns) does, or
# a line that is no count. It logs each call; the step counts standard input.
WC_STUB = r"""#!/usr/bin/env python3
import os, sys
assert sys.argv[1:] == ['-l'], sys.argv
count = sys.stdin.buffer.read().count(b'\n')
with open(os.environ['WC_LOG'], 'a') as log:
    log.write('wc -l\n')
style = os.environ['WC_STYLE']
sys.stdout.write({'gnu': '%d\n', 'bsd': '%8d\n', 'junk': 'many %d\n'}[style] % count)
"""


class ReducedReleaseTools(unittest.TestCase):
    """The nightly's reduced-tools step: the candidate's two-call build in a fresh target, the reduced
    normal graph, and both real no-default-feature tools run on a synthetic input and compared with the
    default tools. The step runs here in bash; only cargo and the tools it builds are stand-ins."""

    def step(self):
        doc = workflow('nightly.yml')
        found = [step for step in steps_of(doc, 'own') if step.get('name') == 'Reduced release tools']
        self.assertEqual(len(found), 1)
        return found[0]

    def run_step(self, wc=None, **env):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name).resolve()
        (root / 'bin').mkdir()
        (root / 'runner').mkdir()
        (root / 'bin' / 'cargo').write_text(REDUCED_CARGO)
        (root / 'bin' / 'cargo').chmod(0o755)
        if wc is not None:
            (root / 'bin' / 'wc').write_text(WC_STUB)
            (root / 'bin' / 'wc').chmod(0o755)
            env.update(WC_STYLE=wc, WC_LOG=str(root / 'wc.log'))
        log = root / 'cargo.log'
        done = subprocess.run(
            ['bash', '-c', self.step()['run']], cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            env=dict(os.environ, PATH=str(root / 'bin') + os.pathsep + os.environ['PATH'],
                     RUNNER_TEMP=str(root / 'runner'), CARGO_TARGET_DIR=str(root / 'kept'),
                     CARGO_LOG=str(log), **env))
        calls = [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []
        return done, calls, root

    def test_r6803_nightly_runs_reduced_tools(self):
        step = self.step()
        self.assertEqual(step['if'], "${{ !cancelled() && matrix.os == 'linux' }}")
        self.assertEqual(step['env'], {'CARGO_NET_OFFLINE': 'true'})
        lines = command_lines(step)
        builds = [line for line in lines if line.startswith('cargo build ') or ' cargo build ' in line]
        self.assertEqual(builds, [
            'CARGO_TARGET_DIR="$reduced" cargo build --release --locked -p rdy-cli --bin rdy',
            'CARGO_TARGET_DIR="$reduced" cargo build --release --locked -p rdy-qa --no-default-features '
            '--bin qa-release-sources --bin qa-release-package',
            'cargo build --release --locked -p rdy-qa --bin qa-release-sources --bin qa-release-package',
        ])
        self.assertIn('rm -rf "$work"', lines)
        self.assertLess(lines.index('rm -rf "$work"'), lines.index(builds[0]))

        done, calls, root = self.run_step()
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        work = root / 'runner' / 'reduced-tools'
        reduced, kept = str(work / 'target'), str(root / 'kept')
        self.assertEqual([(call['args'][:2], call['target']) for call in calls], [
            (['build', '--release'], reduced), (['build', '--release'], reduced), (['build', '--release'], kept),
            (['tree', '--locked'], kept), (['tree', '--locked'], kept)])
        self.assertEqual(calls[1]['args'], ['build', '--release', '--locked', '-p', 'rdy-qa', '--no-default-features',
                                            '--bin', 'qa-release-sources', '--bin', 'qa-release-package'])
        for call in calls[3:]:
            self.assertIn('--no-default-features', call['args'])
            self.assertEqual(call['args'][call['args'].index('-e') + 1], 'normal')
        # both tools of each build ran on the synthetic input and their results were compared
        for kind in ('reduced', 'default'):
            self.assertEqual((work / kind / 'sources' / 'imbl-7.0.2.crate').read_bytes(), b'crate')
            archive = work / kind / 'package' / 'rdy-0.1.0-x86_64-unknown-linux-gnu.tar.gz'
            self.assertEqual((work / kind / 'package.txt').read_text(), str(archive) + '\n')
            self.assertEqual((work / kind / 'unpacked' / 'rdy-0.1.0-x86_64-unknown-linux-gnu' / 'rdy').read_bytes(),
                             (work / 'rdy').read_bytes())
            manifest = (work / kind / 'archive.manifest').read_text().splitlines()
            self.assertEqual([row.split()[:3] for row in manifest], [
                ['0', '644', 'rdy-0.1.0-x86_64-unknown-linux-gnu/LICENSE-MIT'],
                ['0', '755', 'rdy-0.1.0-x86_64-unknown-linux-gnu/rdy']])
        self.assertIn('reduced tools: 1 source crates, 2 archive entries, as the default tools', done.stdout)

        # a difference in what the reduced tools stage, print or package fails the step
        for differ in ('sources', 'output', 'content', 'mode'):
            with self.subTest(differ=differ):
                done, calls, _ = self.run_step(REDUCED_DIFFER=differ)
                self.assertNotEqual(done.returncode, 0)
                self.assertNotIn('as the default tools', done.stdout)
        # a QA-only crate in the reduced graph, or a QA-only direct dependency, fails it before any tool runs
        for extra in ('proptest:graph', 'rcgen:graph', 'rustls:direct', 'rdy-render:direct', 'zstd:direct',
                      'ed25519-dalek:direct', 'proptest:direct'):
            with self.subTest(extra=extra):
                done, calls, root = self.run_step(GRAPH_EXTRA=extra)
                self.assertNotEqual(done.returncode, 0)
                self.assertFalse((root / 'runner' / 'reduced-tools' / 'reduced').exists())

    def test_r69010_reduced_tools_counts_accept_bsd_and_gnu_padding(self):
        # GNU wc prints `1`, BSD wc prints `       1`: the line says the same count for both, and a count the
        # tools did not produce is never accepted.
        for style in ('gnu', 'bsd'):
            for crates in (1, 3, 12):
                with self.subTest(wc=style, crates=crates):
                    done, calls, root = self.run_step(wc=style, REDUCED_CRATES=str(crates))
                    self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
                    work = root / 'runner' / 'reduced-tools'
                    # the counts the step read, taken from the files themselves
                    self.assertEqual(len((work / 'reduced' / 'sources.manifest').read_text().splitlines()), crates)
                    self.assertEqual(len((work / 'reduced' / 'archive.manifest').read_text().splitlines()), 2)
                    self.assertEqual(done.stdout.splitlines()[-1],
                                     f'reduced tools: {crates} source crates, 2 archive entries, as the default tools')
                    self.assertEqual((root / 'wc.log').read_text().splitlines(), ['wc -l', 'wc -l'])
        # a wc that prints no count fails the step: no line says a count it did not read
        done, calls, root = self.run_step(wc='junk')
        self.assertNotEqual(done.returncode, 0)
        self.assertNotIn('as the default tools', done.stdout)
        self.assertIn('no line count', done.stderr)
        # the unpadded count is the only one interpolated: no raw `wc -l` inside the line
        says = [line for line in self.step()['run'].splitlines() if line.startswith('echo "reduced tools:')]
        self.assertEqual(says, ['echo "reduced tools: $sources source crates, $entries archive entries, '
                                'as the default tools"'])


# The two stand-ins of the bench step. `cargo` records each call and proves the bench lock is held by the
# shell, not by the child: it has no descriptor 8 or 9, and a fresh open of the lock file cannot take the lock
# (a test child that outlives the run never holds the bench). It also records whether the turnstile is free.
# With a gate directory it then tells the test it is inside (`ack`: the call's first word) and waits for the
# test's reply (`go`: `ok` or `fail`), so a test holds a process inside the lock without a sleep. `flock` is
# util-linux flock with the one form the step uses, `-x -w 3600 <descriptor>`, on the kernel lock (the Mac has
# no flock command): a holder that is not free tells the test which descriptor it waits on (`blocked`) and then
# waits. `FLOCK_RESULT=timeout-<descriptor>` stands in for that wait's timeout: it exits 1 at once.
BENCH_CARGO = r"""#!/usr/bin/env python3
import fcntl, json, os, sys
args = sys.argv[1:]
lock = os.environ['RDY_BENCH_LOCK']
inherited = {}
for number in (8, 9):
    try:
        os.fstat(number)
        inherited[number] = True
    except OSError:
        inherited[number] = False
try:
    turnstile = os.open(lock + '.turnstile', os.O_RDWR)
except FileNotFoundError:
    free = None
else:
    try:
        fcntl.flock(turnstile, fcntl.LOCK_EX | fcntl.LOCK_NB)
        free = True
    except BlockingIOError:
        free = False
    os.close(turnstile)  # at once: this look must not hold the turnstile
fresh = os.open(lock, os.O_RDWR)
try:
    fcntl.flock(fresh, fcntl.LOCK_EX | fcntl.LOCK_NB)
    held = False
except BlockingIOError:
    held = True
with open(os.environ['BENCH_LOG'], 'a') as log:
    log.write(json.dumps({'id': os.environ['BENCH_ID'], 'args': args, 'fd8_inherited': inherited[8],
                          'fd9_inherited': inherited[9], 'turnstile_free': free, 'lock_held': held,
                          'offline': os.environ.get('CARGO_NET_OFFLINE')}) + '\n')
gate = os.environ.get('BENCH_GATE')
if gate:
    with open(os.path.join(gate, 'ack'), 'w') as ack:
        ack.write(args[0] + '\n')
    with open(os.path.join(gate, 'go')) as go:
        sys.exit(0 if go.readline().strip() == 'ok' else 1)
"""
BENCH_FLOCK = r"""#!/usr/bin/env python3
import fcntl, json, os, sys
args = sys.argv[1:]
with open(os.environ['FLOCK_LOG'], 'a') as log:
    log.write(json.dumps({'id': os.environ['BENCH_ID'], 'args': args}) + '\n')
assert args[:-1] == ['-x', '-w', '3600'] and args[-1] in ('8', '9'), args
number = int(args[-1])
if os.environ.get('FLOCK_RESULT') == 'timeout-' + args[-1]:
    sys.exit(1)
try:
    fcntl.flock(number, fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError:
    gate = os.environ.get('BENCH_GATE')
    if gate:
        with open(os.path.join(gate, 'blocked'), 'w') as blocked:
            blocked.write('blocked ' + args[-1] + '\n')
    fcntl.flock(number, fcntl.LOCK_EX)
"""
BENCH_GUARD = 120  # seconds a test waits for a stand-in before it fails: no wait is part of a pass


class BenchLock(unittest.TestCase):
    """The bench job's lock. Its two steps run here in bash, against a temporary lock folder in place of the
    machine's; only cargo and flock are stand-ins."""
    LOCK_STEP = 'Bench lock path'
    HOLD_STEP = 'Release CLI and deep gate with perf, under the bench lock'
    LOCK_FOLDER = '/var/lock'  # the machine's; a test puts its own folder in its place

    def setUp(self):
        self.doc = workflow('nightly.yml')
        self.steps = self.doc['jobs']['bench']['steps']
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(os.path.realpath(temp.name))
        self.bin = self.root / 'bin'
        self.bin.mkdir()
        for name, source in (('cargo', BENCH_CARGO), ('flock', BENCH_FLOCK)):
            (self.bin / name).write_text(source)
            (self.bin / name).chmod(0o755)
        self.log = self.root / 'cargo.log'
        self.flock_log = self.root / 'flock.log'
        self.open_fds = []
        self.procs = []
        self.gates = {}
        self.addCleanup(self.close_all)

    def close_all(self):
        for proc in self.procs:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
        for fd in self.open_fds:
            os.close(fd)

    def step(self, name):
        found = [step for step in self.steps if step.get('name') == name]
        self.assertEqual(len(found), 1, name)
        return found[0]

    def names(self):
        return [step.get('name') for step in self.steps]

    def lock_folder(self, name='lock'):
        folder = self.root / name
        folder.mkdir()
        return folder

    def run_lock_step(self, folder, env_file):
        run = self.step(self.LOCK_STEP)['run']
        self.assertEqual(run.count(self.LOCK_FOLDER), 1, run)  # else the step would reach the machine's folder
        env = dict(os.environ, GITHUB_ENV=str(env_file))
        return subprocess.run(['bash', '-e', '-c', run.replace(self.LOCK_FOLDER, str(folder))], cwd=self.root, env=env,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def env_file_values(self, env_file):
        values = {}
        for line in env_file.read_text().splitlines():
            key, _, value = line.partition('=')
            values[key] = value
        return values

    def hold_env(self, lock, ident='p1', gate=None, **extra):
        step_env = dict(self.step(self.HOLD_STEP)['env'])
        env = dict(os.environ, PATH=str(self.bin) + os.pathsep + os.environ['PATH'], HOME=str(self.root / 'scratch'),
                   BENCH_LOG=str(self.log), FLOCK_LOG=str(self.flock_log), BENCH_ID=ident, **step_env)
        env.pop('RDY_BENCH_LOCK', None)
        if lock is not None:
            env['RDY_BENCH_LOCK'] = str(lock)
        if gate is not None:
            env['BENCH_GATE'] = str(gate)
        env.update(extra)
        return env

    def start_hold(self, lock, ident, gated=True, **extra):
        """The hold step as a process; with `gated`, its fifos: read `ack`/`blocked`, write `go`."""
        gate = None
        if gated:
            gate = self.root / ('gate-' + ident)
            gate.mkdir()
            for name in ('ack', 'go', 'blocked'):
                os.mkfifo(gate / name)
            # opened read-write, so neither side of a fifo waits for the other to open it
            fds = {name: os.open(gate / name, os.O_RDWR | os.O_NONBLOCK) for name in ('ack', 'go', 'blocked')}
            self.open_fds.extend(fds.values())
            self.gates[ident] = fds
        proc = subprocess.Popen(['bash', '-e', '-c', self.step(self.HOLD_STEP)['run']], cwd=self.root,
                                env=self.hold_env(lock, ident, gate, **extra), stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT, text=True)
        self.procs.append(proc)
        return proc

    def line_from(self, ident, name):
        fd = self.gates[ident][name]
        ready, _, _ = select.select([fd], [], [], BENCH_GUARD)
        self.assertTrue(ready, f'{ident} {name}: nothing within {BENCH_GUARD} s')
        data = b''
        while not data.endswith(b'\n'):
            data += os.read(fd, 1)
        return data.decode().strip()

    def reply(self, ident, word):
        os.write(self.gates[ident]['go'], (word + '\n').encode())

    def finish(self, proc):
        out, _ = proc.communicate(timeout=BENCH_GUARD)
        return proc.returncode, out

    def calls(self):
        if not self.log.exists():
            return []
        return [json.loads(line) for line in self.log.read_text().splitlines()]

    def seen(self):
        return [(call['id'], call['args'][0]) for call in self.calls()]

    def takes(self, path, kind):
        """Whether a new holder gets `kind` on the file now; it lets go at once."""
        fd = os.open(path, os.O_RDWR)
        try:
            fcntl.flock(fd, kind | fcntl.LOCK_NB)
            return True
        except BlockingIOError:
            return False
        finally:
            os.close(fd)

    def build_holds(self, path):
        """A build's shared hold on the file, until the test unlocks the descriptor."""
        fd = os.open(path, os.O_RDWR)
        self.open_fds.append(fd)
        fcntl.flock(fd, fcntl.LOCK_SH | fcntl.LOCK_NB)
        return fd

    def flock_takes(self):
        return [json.loads(line)['args'] for line in self.flock_log.read_text().splitlines()]

    def test_r69010_nightly_uses_the_build_wrapper_bench_lock(self):
        # the lock path is fixed, not from HOME: the lock step names it and nothing derives it again
        names = self.names()
        self.assertLess(names.index(self.LOCK_STEP), names.index('Scratch home'))
        self.assertIn(self.HOLD_STEP, names)
        runs = {step.get('name'): step.get('run', '') for step in self.steps}
        self.assertEqual([name for name, run in runs.items() if 'rdy-bench' in run], [self.LOCK_STEP])
        self.assertEqual([name for name, run in runs.items() if 'rdy-bench.lock' in run], [self.LOCK_STEP])
        self.assertEqual([name for name, run in runs.items() if 'bench.flock' in run], [])
        self.assertEqual([name for name, run in runs.items() if 'RDY_BENCH_LOCK' in run],
                         [self.LOCK_STEP, self.HOLD_STEP])
        self.assertNotIn('HOME', runs[self.LOCK_STEP])
        self.assertNotIn('HOME', runs[self.HOLD_STEP])
        self.assertNotIn('mkdir', runs[self.LOCK_STEP])  # a missing folder is refused, never created
        self.assertIn(f'dir="{self.LOCK_FOLDER}"\n', runs[self.LOCK_STEP])
        self.assertIn('lock="$dir/rdy-bench.lock"\n', runs[self.LOCK_STEP])
        # the turnstile is the lock path plus a suffix, in both steps, so an override moves both
        self.assertIn('turnstile="$lock.turnstile"\n', runs[self.LOCK_STEP])
        self.assertIn('turnstile="$RDY_BENCH_LOCK.turnstile"\n', runs[self.HOLD_STEP])

        # as on the machine, the folder is a link; the path keeps the name the wrapper uses
        real = self.lock_folder('real')
        link = self.root / 'link'
        os.symlink(real, link)
        env_file = self.root / 'github-env'
        env_file.write_text('')
        done = self.run_lock_step(link, env_file)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        lock = link / 'rdy-bench.lock'
        self.assertEqual(env_file.read_text(), f'RDY_BENCH_LOCK={lock}\n')
        self.assertEqual(list(real.iterdir()), [])  # an absent lock or turnstile file is not created here

        # the scratch home step then replaces HOME for every later step; the lock path stays the first one
        scratch_step = self.step('Scratch home')
        scratch_env = dict(os.environ, HOME=str(self.root / 'account'), GITHUB_ENV=str(env_file),
                           RUNNER_TEMP=str(self.root / 'runner'))
        (self.root / 'runner').mkdir()
        done = subprocess.run(['bash', '-e', '-c', scratch_step['run']], cwd=self.root, env=scratch_env,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        values = self.env_file_values(env_file)
        self.assertEqual(values['HOME'], str(self.root / 'runner' / 'home'))
        self.assertEqual(values['RDY_BENCH_LOCK'], str(lock))

        # the hold step, with the later HOME, creates the two absent files, locks them and opens no other
        env = self.hold_env(values['RDY_BENCH_LOCK'], gate=None, HOME=values['HOME'])
        done = subprocess.run(['bash', '-e', '-c', self.step(self.HOLD_STEP)['run']], cwd=self.root, env=env,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(self.seen(), [('p1', 'build'), ('p1', 'qa')])
        for call in self.calls():
            self.assertTrue(call['lock_held'], call)
            self.assertTrue(call['turnstile_free'], call)
        self.assertEqual(sorted(path.name for path in (self.root / 'runner' / 'home').iterdir()), [])
        both = ['rdy-bench.lock', 'rdy-bench.lock.turnstile']
        self.assertEqual(sorted(path.name for path in real.iterdir()), both)
        for name in both:
            self.assertTrue((real / name).is_file(), name)

        # existing files that can be used are accepted, and left as they are
        inodes = {}
        for name in both:
            (real / name).write_text('marker')
            inodes[name] = (real / name).stat().st_ino
        env_file.write_text('')
        done = self.run_lock_step(link, env_file)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(env_file.read_text(), f'RDY_BENCH_LOCK={lock}\n')
        for name in both:
            self.assertEqual((real / name).stat().st_ino, inodes[name], name)
            self.assertEqual((real / name).read_text(), 'marker', name)

        # a folder that is missing, a file or not writable, or a lock or turnstile path that is a folder or
        # cannot be opened: refused, with nothing written for later steps and nothing created
        cases = {}
        cases['missing'] = self.root / 'no-folder'
        cases['a file'] = self.root / 'file-folder'
        cases['a file'].write_text('not a folder')
        cases['lock is a folder'] = self.lock_folder('lock-folder')
        (cases['lock is a folder'] / 'rdy-bench.lock').mkdir()
        cases['turnstile is a folder'] = self.lock_folder('turnstile-folder')
        (cases['turnstile is a folder'] / 'rdy-bench.lock.turnstile').mkdir()
        if hasattr(os, 'geteuid') and os.geteuid() != 0:  # root writes anywhere
            cases['not writable'] = self.lock_folder('read-only')
            cases['not writable'].chmod(0o500)
            self.addCleanup(cases['not writable'].chmod, 0o700)
            for file, name in (('lock', 'rdy-bench.lock'), ('turnstile', 'rdy-bench.lock.turnstile')):
                for state, mode in (('cannot be opened', 0), ('is read-only', 0o400), ('is write-only', 0o200)):
                    label = file + ' ' + state
                    cases[label] = self.lock_folder(label.replace(' ', '-'))
                    (cases[label] / name).write_text('')
                    (cases[label] / name).chmod(mode)
        for label, folder in cases.items():
            with self.subTest(refused=label):
                empty = self.root / ('env-' + label.replace(' ', '-'))
                empty.write_text('')
                done = self.run_lock_step(folder, empty)
                self.assertNotEqual(done.returncode, 0, done.stdout)
                self.assertEqual(empty.read_text(), '')
        self.assertFalse(cases['missing'].exists())

    def test_r69010_bench_lock_spans_build_perf_and_soak(self):
        # the shell that runs the release build and the whole deep invocation takes the turnstile and then the
        # lock first: one step, the exact commands, the lock's descriptor never closed or handed back, the
        # turnstile's closed once the lock is held, neither file touched
        run = self.step(self.HOLD_STEP)['run']
        lines = [line.strip() for line in run.splitlines() if line.strip() and not line.strip().startswith('#')]
        build, deep = 'cargo build --release --locked -p rdy-cli', 'cargo qa --deep --require-all'
        self.assertEqual([line for line in lines if 'cargo' in line], [build + ' 9>&-', deep + ' 9>&-'])
        build, deep = build + ' 9>&-', deep + ' 9>&-'  # the shell holds the lock; a child does not carry it on
        take = [line for line in lines if line.startswith('flock ')]
        self.assertEqual(take, ['flock -x -w 3600 8 || { echo "the bench is busy: no exclusive lock on '
                                '$turnstile within 3600 s"; exit 75; }',
                                'flock -x -w 3600 9 || { echo "the bench is busy: no exclusive lock on '
                                '$RDY_BENCH_LOCK within 3600 s"; exit 75; }'])
        opened = [line for line in lines if line.startswith('exec ')]
        self.assertEqual(len(opened), 3)
        self.assertEqual(opened[0], 'exec 8<>"$turnstile" || '  # read-write: no truncation
                                    '{ echo "cannot open the bench turnstile $turnstile"; exit 1; }')
        self.assertEqual(opened[1], 'exec 9<>"$RDY_BENCH_LOCK" || '
                                    '{ echo "cannot open the bench lock $RDY_BENCH_LOCK"; exit 1; }')
        self.assertEqual(opened[2], 'exec 8>&-')
        order = [opened[0], opened[1], take[0], take[1], opened[2], build, deep]
        positions = [lines.index(line) for line in order]
        self.assertEqual(positions, sorted(positions))
        self.assertEqual(lines[0], 'set -eu')
        for line in (build, deep):  # a failing command fails the step: no `||`, no `&&` list, no `true`
            self.assertNotRegex(line, r'\|\||&&|;|\btrue\b')
        for word in ('9<&-', 'flock -u', 'flock -n', 'rm ', 'unlink', 'mv ', 'ln ', 'trap', 'continue-on-error',
                     'rdy-bench.lock'):
            self.assertNotIn(word, run, word)
        # no other step of the job builds or runs the gate, so nothing measured runs outside the lock
        for step in self.steps:
            if step.get('name') != self.HOLD_STEP:
                self.assertNotIn('cargo build', step.get('run', ''), step.get('name'))
                self.assertNotIn('cargo qa', step.get('run', ''), step.get('name'))
        step = self.step(self.HOLD_STEP)
        self.assertEqual(step['env'], {'CARGO_NET_OFFLINE': 'true'})
        self.assertNotIn('if', step)
        self.assertNotIn('continue-on-error', step)
        self.assertNotIn('continue-on-error', self.doc['jobs']['bench'])
        # the report upload and the failing-tests listing keep their conditions, after the locked step
        names = self.names()
        self.assertEqual(self.step('Upload the qa report')['if'], 'always()')
        self.assertEqual(self.step('Failing tests')['if'], 'failure()')
        self.assertLess(names.index(self.HOLD_STEP), names.index('Failing tests'))
        self.assertLess(names.index('Failing tests'), names.index('Upload the qa report'))
        self.assertEqual(self.step('Upload the qa report')['with']['path'], 'target/qa/report.*')

        # two processes: neither the build nor the deep gate of the second starts while the first holds the
        # lock; both start after its release
        lock = self.lock_folder() / 'rdy-bench.lock'
        turnstile = lock.parent / 'rdy-bench.lock.turnstile'
        inodes = {}
        for path in (lock, turnstile):
            path.write_text('marker')
            inodes[path] = path.stat().st_ino
        first = self.start_hold(lock, 'p1')
        self.assertEqual(self.line_from('p1', 'ack'), 'build')  # inside the lock, in the release build
        second = self.start_hold(lock, 'p2')
        # the first let go of the turnstile, so the second has it and waits for the lock, running nothing
        self.assertEqual(self.line_from('p2', 'blocked'), 'blocked 9')
        self.assertFalse(self.takes(turnstile, fcntl.LOCK_SH))  # no new build passes while it waits
        self.assertEqual(self.seen(), [('p1', 'build')])
        self.reply('p1', 'ok')
        self.assertEqual(self.line_from('p1', 'ack'), 'qa')  # the deep gate, perf and soak included, still held
        self.assertEqual(self.seen(), [('p1', 'build'), ('p1', 'qa')])
        self.assertIsNone(second.poll())
        self.reply('p1', 'ok')
        self.assertEqual(self.finish(first)[0], 0)
        self.assertEqual(self.line_from('p2', 'ack'), 'build')
        self.reply('p2', 'ok')
        self.assertEqual(self.line_from('p2', 'ack'), 'qa')
        self.reply('p2', 'ok')
        self.assertEqual(self.finish(second)[0], 0)
        self.assertEqual(self.seen(), [('p1', 'build'), ('p1', 'qa'), ('p2', 'build'), ('p2', 'qa')])
        for call in self.calls():
            self.assertFalse(call['fd8_inherited'], call)
            self.assertFalse(call['fd9_inherited'], call)  # the shell keeps the descriptor, a leaked child cannot
            self.assertTrue(call['lock_held'], call)  # and the lock is held while the child runs
            self.assertEqual(call['offline'], 'true')
        self.assertEqual([call['args'] for call in self.calls()[:2]], [build.split()[1:-1], deep.split()[1:-1]])
        # free while the step runs cargo, except in the first's deep gate, where the second is queued on it
        self.assertEqual([call['turnstile_free'] for call in self.calls()], [True, False, True, True])
        # both files are the same files as before, and were not truncated
        for path in (lock, turnstile):
            self.assertEqual(path.stat().st_ino, inodes[path], path.name)
            self.assertEqual(path.read_text(), 'marker', path.name)
        takes = [['-x', '-w', '3600', '8'], ['-x', '-w', '3600', '9']]
        self.assertEqual(self.flock_takes(), takes * 2)

    def test_r69010_bench_turnstile_holds_back_new_builds_while_the_step_waits(self):
        lock = self.lock_folder() / 'rdy-bench.lock'
        turnstile = lock.parent / 'rdy-bench.lock.turnstile'
        lock.write_text('')
        turnstile.write_text('')

        # a build between its two takes holds the turnstile shared: the step waits there, without the lock
        passing = self.build_holds(turnstile)
        running = self.build_holds(lock)  # and an earlier build's command is still running
        proc = self.start_hold(lock, 'p1')
        self.assertEqual(self.line_from('p1', 'blocked'), 'blocked 8')
        self.assertEqual(self.calls(), [])
        self.assertTrue(self.takes(lock, fcntl.LOCK_SH))

        # it has the turnstile and waits for the running build: a new build cannot pass
        fcntl.flock(passing, fcntl.LOCK_UN)
        self.assertEqual(self.line_from('p1', 'blocked'), 'blocked 9')
        self.assertFalse(self.takes(turnstile, fcntl.LOCK_SH))
        self.assertEqual(self.calls(), [])

        # once cargo runs, the turnstile is free and the lock is held
        fcntl.flock(running, fcntl.LOCK_UN)
        for word in ('build', 'qa'):
            self.assertEqual(self.line_from('p1', 'ack'), word)
            self.assertTrue(self.takes(turnstile, fcntl.LOCK_EX), word)
            self.assertFalse(self.takes(lock, fcntl.LOCK_SH), word)
            self.reply('p1', 'ok')
        self.assertEqual(self.finish(proc)[0], 0)
        for call in self.calls():
            self.assertFalse(call['fd8_inherited'], call)
            self.assertFalse(call['fd9_inherited'], call)
            self.assertTrue(call['turnstile_free'], call)
            self.assertTrue(call['lock_held'], call)

    def test_r69010_bench_lock_contention_and_failure_never_run_unlocked(self):
        lock = self.lock_folder() / 'rdy-bench.lock'
        turnstile = lock.parent / 'rdy-bench.lock.turnstile'
        inodes = {}
        for path in (lock, turnstile):
            path.write_text('marker')
            inodes[path] = path.stat().st_ino

        # a failing child releases the lock for the next holder, and the failed step runs nothing more
        for failing in ('build', 'qa'):
            with self.subTest(failing=failing):
                self.log.write_text('')
                first = self.start_hold(lock, 'f-' + failing + '-1')
                one, two = 'f-' + failing + '-1', 'f-' + failing + '-2'
                self.assertEqual(self.line_from(one, 'ack'), 'build')
                second = self.start_hold(lock, two)
                self.assertEqual(self.line_from(two, 'blocked'), 'blocked 9')
                self.assertEqual(self.seen(), [(one, 'build')])
                if failing == 'build':
                    self.reply(one, 'fail')
                else:
                    self.reply(one, 'ok')
                    self.assertEqual(self.line_from(one, 'ack'), 'qa')
                    self.assertEqual(self.seen(), [(one, 'build'), (one, 'qa')])
                    self.assertIsNone(second.poll())
                    self.reply(one, 'fail')
                code, _ = self.finish(first)
                self.assertNotEqual(code, 0)
                self.assertEqual(self.line_from(two, 'ack'), 'build')  # released: the next holder enters
                self.reply(two, 'ok')
                self.assertEqual(self.line_from(two, 'ack'), 'qa')
                self.reply(two, 'ok')
                self.assertEqual(self.finish(second)[0], 0)
                expected = [(one, 'build')] + ([(one, 'qa')] if failing == 'qa' else [])
                self.assertEqual(self.seen(), expected + [(two, 'build'), (two, 'qa')])

        # either wait ends without its lock: the step fails, and neither the build nor the gate runs
        takes = [['-x', '-w', '3600', '8'], ['-x', '-w', '3600', '9']]
        for number, path, made in (('8', turnstile, takes[:1]), ('9', lock, takes)):
            with self.subTest(timed_out=path.name):
                self.log.write_text('')
                self.flock_log.write_text('')
                proc = self.start_hold(lock, 'timed-out-' + number, gated=False, FLOCK_RESULT='timeout-' + number)
                code, out = self.finish(proc)
                self.assertEqual(code, 75, out)
                self.assertIn(f'the bench is busy: no exclusive lock on {path} within 3600 s', out)
                self.assertEqual(self.calls(), [])
                self.assertEqual(self.flock_takes(), made)

        # no lock path, a folder that does not exist, or a lock or turnstile path that cannot be opened:
        # nothing is waited for, nothing runs and no file appears in place of the one refused
        bad_lock = self.lock_folder('bad-lock') / 'rdy-bench.lock'
        bad_lock.mkdir()
        bad_turnstile = self.lock_folder('bad-turnstile') / 'rdy-bench.lock'
        (bad_turnstile.parent / 'rdy-bench.lock.turnstile').mkdir()
        gone = self.root / 'gone' / 'rdy-bench.lock'
        cases = [('unset', None, 'no bench lock path'),
                 ('no folder', gone, f'cannot open the bench turnstile {gone}.turnstile'),
                 ('lock is a folder', bad_lock, f'cannot open the bench lock {bad_lock}'),
                 ('turnstile is a folder', bad_turnstile, f'cannot open the bench turnstile {bad_turnstile}.turnstile')]
        for label, path, says in cases:
            with self.subTest(refused=label):
                self.log.write_text('')
                self.flock_log.write_text('')
                proc = self.start_hold(path, 'refused-' + label.replace(' ', '-'), gated=False)
                code, out = self.finish(proc)
                self.assertEqual(code, 1, out)
                self.assertIn(says, out)
                self.assertEqual(self.calls(), [])
                self.assertEqual(self.flock_log.read_text(), '')
        self.assertFalse((self.root / 'gone').exists())
        self.assertFalse((self.root / 'scratch').exists())
        self.assertFalse(bad_turnstile.exists())

        # the same two files through all of it
        for path in (lock, turnstile):
            self.assertEqual(path.stat().st_ino, inodes[path], path.name)
            self.assertEqual(path.read_text(), 'marker', path.name)
        self.assertEqual(sorted(path.name for path in lock.parent.iterdir()),
                         ['rdy-bench.lock', 'rdy-bench.lock.turnstile'])


if __name__ == '__main__':
    unittest.main()
