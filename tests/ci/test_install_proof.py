"""The hosted Windows install proof: the workflow that installs a published release on a hosted runner.

The workflow is read as text and as YAML, in the style of the other CI pins. Nothing here reaches GitHub.
"""
from pathlib import Path
import re
import unittest

import yaml  # test-only, hash-pinned in tests/ci/requirements-release-producers.txt

ROOT = Path(__file__).resolve().parents[2]
PATH = ROOT / '.github/workflows/install-proof.yml'
WINDOWS = 'x86_64-pc-windows-msvc'


class r6506_InstallProof(unittest.TestCase):
    def setUp(self):
        self.text = PATH.read_text()
        self.doc = yaml.safe_load(self.text)

    def test_r6506_the_install_proof_runs_the_whole_windows_path(self):
        # Triggers: a push to an install-proof branch, or a manual run for a published version.
        on = self.doc.get('on', self.doc.get(True))
        self.assertEqual(sorted(on), ['push', 'workflow_dispatch'])
        self.assertEqual(on['push'], {'branches': ['install-proof/**']})
        version = on['workflow_dispatch']['inputs']['version']
        self.assertEqual(version['default'], '0.64.0')
        self.assertEqual(self.doc['permissions'], {'contents': 'read'})
        # One job on a hosted Windows runner, read only, with a hang guard.
        self.assertEqual(list(self.doc['jobs']), ['install-proof'])
        job = self.doc['jobs']['install-proof']
        self.assertEqual(job['name'], 'Native install proof (' + WINDOWS + ')')
        self.assertEqual(job['runs-on'], 'windows-2025')
        self.assertEqual(job['timeout-minutes'], 60)
        self.assertIn('    # a hang guard, not a budget verdict\n    timeout-minutes: 60\n', self.text)
        self.assertEqual(job['permissions'], {'contents': 'read'})
        steps = job['steps']
        # the pinned checkout, without a stored credential
        self.assertTrue(steps[0]['uses'].startswith('actions/checkout@'), steps[0])
        self.assertIs(steps[0]['with']['persist-credentials'], False)
        self.assertNotIn('ref', steps[0]['with'])
        self.assertTrue(steps[1]['uses'].startswith('actions/setup-python@'), steps[1])
        self.assertEqual(steps[1]['with'], {'python-version': '3.13'})
        runs = [s.get('run', '') for s in steps]
        for s in steps:
            if 'run' in s:
                self.assertEqual(s['shell'], 'pwsh', s)
        # the toolchain of checker-windows, then the checker build
        self.assertIn('rustup toolchain install 1.99.0 --profile minimal', runs)
        self.assertIn('rustup default 1.99.0', runs)
        build = runs.index('cargo build --locked --release -p rdy-qa --bin qa-release-install')
        # the three files of the published release, with the job's own read-only token
        download = next(i for i, r in enumerate(runs) if 'gh release download' in r)
        self.assertLess(build, download)
        fetch = runs[download]
        self.assertIn('gh release download "v$env:VERSION" --repo $env:GITHUB_REPOSITORY --dir $download', fetch)
        patterns = re.findall(r'--pattern (\S+)', fetch)
        self.assertEqual(patterns, ['SHA256SUMS', 'SHA256SUMS.sig', '"rdy-$env:VERSION-' + WINDOWS + '.tar.gz"'])
        self.assertIn('Join-Path $env:USERPROFILE', fetch)
        self.assertIn('New-Item -ItemType Directory -Path $download', fetch)
        self.assertEqual(steps[download]['env']['GH_TOKEN'], '${{ github.token }}')
        self.assertEqual(job['env']['VERSION'], "${{ inputs.version || '0.64.0' }}")
        self.assertIn("if ($env:VERSION -cnotmatch '^0\\.[0-9]+\\.0$')", fetch)
        # the commit is the release tag's commit
        self.assertIn('git fetch --no-tags --depth=1 origin "+refs/tags/v$($env:VERSION):refs/tags/v$($env:VERSION)"',
                      fetch)
        self.assertIn('$commit = git rev-list -n1 "v$env:VERSION"', fetch)
        # the install script that the candidate runs, on the files just downloaded
        self.assertIn('& ./scripts/release/install-windows.ps1 -Download $download -Checker '
                      "(Join-Path $env:GITHUB_WORKSPACE 'target\\release\\qa-release-install.exe') "
                      '-Version $env:VERSION -Commit $commit -Work $work', fetch)
        self.assertIn('if ($LASTEXITCODE -ne 0) { exit 1 }', fetch)
        self.assertEqual(download, len(steps) - 1)
        # no secret, no OIDC token, no upload
        for word in ('secrets.', 'id-token', 'upload-artifact', 'environment:', 'contents: write'):
            self.assertNotIn(word, self.text, word)
        for action in re.findall(r'uses: (\S+)', self.text):
            self.assertRegex(action, r'^actions/(checkout|setup-python)@[0-9a-f]{40}$')


if __name__ == '__main__':
    unittest.main()
