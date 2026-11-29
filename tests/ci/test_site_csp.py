"""The site's two Content-Security-Policy constants authorize the one fixed inline script by its hash.

The script is crates/rdy-render/theme/rdy-standard/js/init.js, served inline from rdy_render's INIT_JS.
Nothing here reaches the network.
"""
import base64
import hashlib
from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[2]
HTTP_RS = ROOT / 'crates/rdy-daemon/src/site/http.rs'
INIT_JS = ROOT / 'crates/rdy-render/theme/rdy-standard/js/init.js'


def constant(name):
    match = re.search(r'pub const ' + name + r': &str = "([^"]*)";', HTTP_RS.read_text())
    assert match, name
    return match.group(1)


class SiteCsp(unittest.TestCase):
    def test_r62012_csp_hash_matches_exact_init_bytes(self):
        digest = base64.b64encode(hashlib.sha256(INIT_JS.read_bytes()).digest()).decode()
        source = "'sha256-" + digest + "'"
        for name, form_action in (('CSP', "'none'"), ('UI_CSP', "'self'")):
            policy = constant(name)
            self.assertIn("script-src 'self' " + source + ';', policy, name)
            self.assertNotIn("script-src 'self' 'unsafe-inline'", policy, name)
            self.assertIn("style-src 'self' 'unsafe-inline';", policy, name)
            self.assertTrue(policy.endswith('form-action ' + form_action), name)


if __name__ == '__main__':
    unittest.main()
