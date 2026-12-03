"""No Python test stub dies by a crash signal.

On macOS the Python that runs these tests is an app bundle (Xcode's Python.app). When a Python
process dies by a crash signal (SIGILL, SIGSEGV, SIGABRT, SIGBUS, SIGFPE, SIGTRAP, SIGSYS),
macOS writes a crash report and opens a "Python quit unexpectedly" dialog on every test run.
A stub that must die by a signal uses SIGKILL, or hands the signal to /bin/sh (for example
os.execv("/bin/sh", ["sh", "-c", "kill -ILL $$"])), which keeps the pid and the signal but
shows no dialog. This check has caught the pattern twice (a profdata stub, then a qemu stub).
"""
from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[2]
CRASH = r'SIG(?:ILL|SEGV|ABRT|BUS|FPE|TRAP|SYS)'
# a Python call that raises a crash signal in its own process, or aborts it
PATTERNS = (
    re.compile(r'\bsignal\.' + CRASH + r'\b'),
    re.compile(r'\bsignal\.raise_signal\s*\('),
    re.compile(r'\bos\.abort\s*\('),
    re.compile(r'\bfaulthandler\._(?:sigsegv|sigabrt|sigfpe|sigbus|sigill)\s*\('),
)
SCANNED = ('tests/ci', 'scripts')


def offenders():
    found = []
    for top in SCANNED:
        for path in sorted((ROOT / top).rglob('*.py')):
            if path.resolve() == Path(__file__).resolve():
                continue
            for n, line in enumerate(path.read_text(encoding='utf-8').splitlines(), 1):
                code = line.split('#', 1)[0]
                if any(p.search(code) for p in PATTERNS):
                    found.append(f'{path.relative_to(ROOT)}:{n}: {line.strip()}')
    return found


class NoCrashSignalStubs(unittest.TestCase):
    def test_no_python_stub_raises_a_crash_signal_in_itself(self):
        self.assertEqual(offenders(), [], 'use SIGKILL, or exec /bin/sh and kill -ILL $$ there')

    def test_the_check_sees_the_old_forms(self):
        for line in ('    os.kill(os.getpid(), signal.SIGILL)',
                     "'    os.kill(os.getpid(), signal.SIGSEGV)\\n'",
                     'signal.raise_signal(4)', 'os.abort()'):
            self.assertTrue(any(p.search(line) for p in PATTERNS), line)
        for line in ('os.kill(os.getpid(), signal.SIGKILL)',
                     'os.execv("/bin/sh", ["sh", "-c", "kill -ILL $$"])'):
            self.assertFalse(any(p.search(line) for p in PATTERNS), line)


if __name__ == '__main__':
    unittest.main()
