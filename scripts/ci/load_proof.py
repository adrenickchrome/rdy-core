#!/usr/bin/env python3
"""Prove the new or changed Rust tests under load.

`pick --base <rev>` compares the merge base of <rev> and HEAD with HEAD and prints one line for each
changed test, in diff order: package, target (lib, bin:<name>, test:<name>, example:<name>) and the
test's path as libtest prints it. A test is changed when its span (doc comment and attributes through
the closing brace) holds an added or changed line, or the place of a deletion. Changed test code that
no such line covers, and changed tests that cannot be named, are told on stderr.

`run <pick>...` builds the picked test binaries once. For each pick it runs the rest of its binary and,
beside that, 20 copies of the test at once. A copy passes when it exits 0 and reports 1 passed test.
One miss fails the run. A test that a cap leaves out is "not proven", which does not fail the run.

A round in which the kernel refused a task, because of the task limit of the cgroup, is void: it says
nothing for or against the test. The test then runs once more with 3 copies, and they decide. A second
void round leaves the test "not proven". Where the count of refused tasks cannot be read, no round is
void.

A test that skips itself passes without testing anything, so it is "not proven" too, unless a copy
failed.

A test may leave a daemon behind, which leaves its process group and clears its environment. On Linux
`run` therefore adopts the orphans among its descendants, and after each round and at its end it
kills its children until none is left. It signals nothing else. Elsewhere a detached process stays.
"""
import argparse
import ctypes
import json
import os
import posixpath
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
try:
    import tomllib
except ModuleNotFoundError:  # before Python 3.11
    import tomli as tomllib

FIXTURES = 'crates/rdy-qa/fixtures/'
QA = 'rdy-qa'
COPIES = 20
VOID_COPIES = 3   # the copies of the one round that follows a void round
MAX_TESTS = 30
TEST_SECONDS = 15 * 60
COMMAND_SECONDS = 20 * 60
TAIL_LINES = 60
PR_SET_CHILD_SUBREAPER = 36
# libtest writes `test <name> ... ` first on the same line when it runs one test thread
SKIPPED = re.compile(rb'^(?:test .*? \.\.\. )?RDY-QA-SKIP ([^\n]*)', re.M)
clock = time.monotonic

# --- reading Rust source -----------------------------------------------------------------------

TOKEN = re.compile(r'''
    (?P<space>\s+) | (?P<line>//[^\n]*) | (?P<block>/\*) | (?P<raw>[bc]?r(?P<hashes>\#*)")
  | (?P<str>[bc]?"(?:\\.|[^"\\])*") | (?P<char>b?'(?:\\[^\n][^'\n]*|[^\\'\n])') | (?P<life>'\w+)
  | (?P<ident>(?:r\#)?[^\W\d]\w*) | (?P<num>\d\w*) | (?P<punct>::|.)
''', re.X | re.S)
COMMENT_EDGE = re.compile(r'/\*|\*/')
MODIFIERS = {'pub', 'async', 'unsafe', 'const', 'extern', 'default'}
ITEMS = {'fn', 'mod', 'struct', 'enum', 'union', 'impl', 'trait', 'use', 'static', 'const', 'type'}


def lex(text):
    """[(kind, text, first line, last line)] without spaces and plain comments. Doc comments stay."""
    out, pos, line = [], 0, 1
    while pos < len(text):
        m = TOKEN.match(text, pos)
        kind, end = m.lastgroup, m.end()
        if kind == 'hashes':
            kind = 'raw'
        if kind == 'block':
            depth = 1
            while depth:
                edge = COMMENT_EDGE.search(text, end)
                if not edge:
                    end = len(text)
                    break
                depth += 1 if edge.group() == '/*' else -1
                end = edge.end()
        elif kind == 'raw':
            close = text.find('"' + m.group('hashes'), end)
            end = len(text) if close < 0 else close + 1 + len(m.group('hashes'))
        word = text[pos:end]
        last = line + word.count('\n')
        if kind in ('line', 'block'):
            doc = word.startswith(('///', '/**')) and not word.startswith(('////', '/***', '/**/'))
            if doc:
                out.append(('doc', word, line, last))
        elif kind != 'space':
            out.append((kind, word, line, last))
        line, pos = last, end
    return out


def is_cfg_test(words):
    """Whether the words of an attribute are a `cfg` that names `test` outside `not(..)`."""
    if words[:1] != ['cfg']:
        return False
    depth, skip = 0, None
    for i, word in enumerate(words):
        if word == '(':
            depth += 1
            if skip is None and words[i - 1] == 'not':
                skip = depth
        elif word == ')':
            if skip == depth:
                skip = None
            depth -= 1
        elif word == 'test' and skip is None:
            return True
    return False


class Source:
    """The test functions, module declarations and test-only spans of one file."""

    def __init__(self, text):
        self.tests = []    # (first line, last line, inline modules, name)
        self.decls = []    # (name, path attribute, inline modules [(name, path)], test only)
        self.regions = []  # spans of test-only code
        self.opaque = []   # spans of macro bodies that make tests whose names cannot be told
        self.odd = []      # why a module cannot be located
        tokens = lex(text)
        self.code = set()
        for kind, _, first, last in tokens:
            if kind != 'doc':
                self.code.update(range(first, last + 1))
        self._scan(tokens)

    def _scan(self, tokens):
        words = [t[1] if t[0] in ('punct', 'ident') else '' for t in tokens]
        match, opened = {}, []
        for i, word in enumerate(words):
            if word and word in '([{':
                opened.append(i)
            elif word and word in ')]}' and opened:
                match[opened.pop()] = i
        end_of = lambda i: match.get(i, len(tokens) - 1)
        stack = []  # for each open brace: (module name, path, test only) or None
        makers = set()  # macros that make one test, named by their first argument
        start, attrs, i, count = None, [], 0, len(tokens)
        while i < count:
            word, line = words[i], tokens[i][2]
            following = words[i + 1:i + 3] + ['', '']
            modules = [m for m in stack if m]
            if tokens[i][0] == 'doc':
                if not tokens[i][1].startswith(('//!', '/*!')):
                    start = start or line
                i += 1
                continue
            if word == '#' and following[0] == '[':
                start = start or line
                close = end_of(i + 1)
                attrs.append([t[1] for t in tokens[i + 2:close]])
                i = close + 1
                continue
            if word == '#' and following[:2] == ['!', '[']:
                close = end_of(i + 2)
                if is_cfg_test([t[1] for t in tokens[i + 3:close]]):
                    brace = next((j for j in range(i - 1, -1, -1)
                                  if words[j] == '{' and end_of(j) > i), None)
                    self.regions.append((tokens[brace][2], tokens[end_of(brace)][3])
                                        if brace is not None else (1, tokens[-1][3]))
                i = close + 1
                continue
            cfg_test = any(is_cfg_test(a) for a in attrs)
            is_test = any(a == ['test'] or a[:3] == ['tokio', '::', 'test'] for a in attrs)
            if word == 'macro_rules' and following[0] == '!':
                close = end_of(i + 3)
                body = words[i + 3:close]
                made = [j for j in range(len(body)) if body[j:j + 3] == ['#', '[', 'test']
                        or body[j:j + 5] == ['#', '[', 'tokio', '::', 'test']]
                if made:
                    names = [body[j + 1:j + 3] for j in range(len(body)) if body[j] == 'fn']
                    if (len(made) == 1 and body[1:3] == ['(', '$'] and body[4:6] == [':', 'ident']
                            and ['$', body[3]] in names):
                        makers.add(following[1])
                    else:
                        self.opaque.append((line, tokens[close][3]))
                start, attrs, i = None, [], close + 1
                continue
            if word in makers and following[0] == '!' and following[1] in ('(', '{', '['):
                close = end_of(i + 2)
                self.tests.append((start or line, tokens[close][3], tuple(m[0] for m in modules),
                                   words[i + 3]))
                start, attrs, i = None, [], close + 1
                continue
            if word == 'mod' and following[1] in ('{', ';'):
                path = None
                for a in attrs:
                    if a[:2] == ['path', '=']:
                        path = a[2].strip('"')
                    elif a[:1] == ['cfg_attr'] and 'path' in a:
                        self.odd.append('line %d: a cfg_attr chooses the module file' % line)
                name = following[0]
                test_only = cfg_test or any(m[2] for m in modules)
                if following[1] == ';':
                    self.decls.append((name, path, [m[:2] for m in modules], test_only))
                else:
                    stack.append((name, path, test_only))
                    if cfg_test:
                        self.regions.append((start or line, tokens[end_of(i + 2)][3]))
                start, attrs, i = None, [], i + 3
                continue
            if word == 'fn' and following[0] and (is_test or cfg_test):
                j = i + 2
                while j < count and words[j] not in ('{', ';'):
                    j = end_of(j) + 1 if words[j] in ('(', '[') else j + 1
                last = tokens[end_of(j) if j < count and words[j] == '{' else min(j, count - 1)][3]
                if is_test:
                    self.tests.append((start or line, last, tuple(m[0] for m in modules), following[0]))
                else:
                    self.regions.append((start or line, last))
                start, attrs, i = None, [], (end_of(j) if words[j] == '{' else j) + 1
                continue
            if attrs and word in MODIFIERS:
                i += 1
                if words[i] == '(':
                    i = end_of(i) + 1
                elif i < count and tokens[i][0] == 'str':
                    i += 1
                continue
            if cfg_test:
                # any other test-only item: through its braces, its `;` or, for a field, its `,`
                stops = ('{', ';') if word in ITEMS else ('{', ';', ',', '}')
                j = i
                while j < count - 1 and words[j] not in stops:
                    j = end_of(j) + 1 if words[j] in ('(', '[') else j + 1
                j = min(j, count - 1)
                self.regions.append((start, tokens[end_of(j) if words[j] == '{' else j][3]))
            start, attrs = None, []
            if word == '{':
                stack.append(None)
            elif word == '}' and stack:
                stack.pop()
            i += 1


# --- the workspace tree ------------------------------------------------------------------------

def git(root, *args, data=None):
    return subprocess.run(['git', '-C', root, *args], input=data, stdout=subprocess.PIPE,
                          check=True).stdout


def read_blobs(root, specs):
    """{spec: text} for `<rev>:<path>` specs, in one git call."""
    out = git(root, 'cat-file', '--batch', data=''.join(s + '\n' for s in specs).encode())
    texts, pos = {}, 0
    for spec in specs:
        eol = out.index(b'\n', pos)
        size = int(out[pos:eol].split()[-1])
        texts[spec] = out[eol + 1:eol + 1 + size].decode('utf-8', 'replace')
        pos = eol + 2 + size
    return texts


def targets(directory, manifest, files):
    """[(target, root file, harness)] of one package that `cargo test` can build."""
    package = manifest['package']
    inside = sorted(f[len(directory):] for f in files if f.startswith(directory) and f.endswith('.rs'))
    found = []

    def auto(folder):
        for f in inside:
            parts = f.split('/')
            if f.startswith(folder) and len(parts) == folder.count('/') + 1:
                yield parts[-1][:-3], f
            elif f.startswith(folder) and len(parts) == folder.count('/') + 2 and parts[-1] == 'main.rs':
                yield parts[-2], f

    lib = manifest.get('lib', {})
    lib_path = lib.get('path', 'src/lib.rs')
    if lib_path in inside and lib.get('test', True):
        found.append(('lib', lib_path, True))
    for key, kind, folder, flag in (('bin', 'bin', 'src/bin/', 'autobins'),
                                    ('test', 'test', 'tests/', 'autotests'),
                                    ('example', 'example', 'examples/', 'autoexamples')):
        entries = {}
        if package.get(flag, True):
            entries = {name: {'path': path} for name, path in auto(folder)}
            if kind == 'bin' and 'src/main.rs' in inside:
                entries[package['name']] = {'path': 'src/main.rs'}
        for given in manifest.get(key, []):
            name = given['name']
            entry = dict(entries.get(name, {}), **given)
            if 'path' not in entry:
                entry['path'] = folder + name + '.rs'
            entries = {n: e for n, e in entries.items() if n == name or e['path'] != entry['path']}
            entries[name] = entry
        for name, entry in sorted(entries.items()):
            if entry.get('test', kind != 'example'):
                found.append(('%s:%s' % (kind, name), entry['path'], entry.get('harness', True)))
    return [(t, posixpath.normpath(directory + p), h) for t, p, h in found]


class Tree:
    """Which targets reach each file of HEAD, and under which module path."""

    def __init__(self, root):
        self.root = root
        files = git(root, 'ls-tree', '-r', '-z', '--name-only', 'HEAD').decode().split('\0')
        self.files = {f for f in files if f}
        specs = ['HEAD:' + f for f in sorted(self.files)
                 if f.endswith(('.rs', 'Cargo.toml')) and not f.startswith(FIXTURES)]
        self.texts = {s[5:]: t for s, t in read_blobs(root, specs).items()}
        self.parsed, self.contexts, self.odd = {}, {}, []
        top = tomllib.loads(self.texts.get('Cargo.toml', ''))
        members = top.get('workspace', {}).get('members', [])
        for path, text in sorted(self.texts.items()):
            if posixpath.basename(path) != 'Cargo.toml':
                continue
            directory = path[:-len('Cargo.toml')]
            manifest = tomllib.loads(text)
            member = any(re.fullmatch(re.escape(m).replace(r'\*', '[^/]+'), directory[:-1])
                         for m in members)
            if 'package' not in manifest or not (member or not directory):
                continue
            name = manifest['package']['name']
            for target, start, harness in targets(directory, manifest, self.files):
                if start in self.texts:
                    test_only = target.startswith('test:') or name == QA
                    self._walk(start, (name, target, harness), (), posixpath.dirname(start),
                               test_only, set())

    def source(self, path):
        if path not in self.parsed:
            self.parsed[path] = Source(self.texts[path])
        return self.parsed[path]

    def _walk(self, path, target, modules, directory, test_only, seen):
        if (path, modules) in seen:
            return
        seen.add((path, modules))
        self.contexts.setdefault(path, []).append((target, modules, test_only))
        if not re.search(r'\bmod\b', self.texts[path]):
            return
        source = self.source(path)
        self.odd += ['%s: %s' % (path, why) for why in source.odd]
        for name, attribute, inline, only in source.decls:
            base = posixpath.join(directory, *[p or n for n, p in inline])
            if attribute:
                here = base if inline else posixpath.dirname(path)
                child = posixpath.normpath(posixpath.join(here, attribute))
                below = posixpath.dirname(child)
            else:
                child = posixpath.join(base, name + '.rs')
                below = posixpath.join(base, name)
                if child not in self.texts:
                    child = posixpath.join(base, name, 'mod.rs')
            if child in self.texts:
                inner = modules + tuple(n for n, _ in inline) + (name,)
                self._walk(child, target, inner, below, test_only or only, seen)


# --- pick --------------------------------------------------------------------------------------

def changes(root, base):
    """[(old path, new path)] of the changed Rust files, in diff order."""
    fields = git(root, 'diff', '--name-status', '-z', '-M', base, 'HEAD').decode().split('\0')
    out, i = [], 0
    while i < len(fields) - 1:
        status = fields[i][0]
        old = fields[i + 1]
        new = fields[i + 2] if status in 'RC' else old
        i += 3 if status in 'RC' else 2
        if status != 'D' and new.endswith('.rs') and not new.startswith(FIXTURES):
            out.append((None if status == 'A' else old, new))
    return out


def hunks(root, base, old, new):
    """[(old lines, new lines, the new line after which a pure deletion sits)]."""
    paths = [new] if old in (None, new) else [old, new]
    out = git(root, 'diff', '--no-color', '--no-ext-diff', '--no-textconv', '-U0', '-M', base, 'HEAD',
              '--', *paths).decode('utf-8', 'replace')
    found = []
    for m in re.finditer(r'^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@', out, re.M):
        a, b, c, d = (int(g) if g is not None else 1 for g in m.groups())
        found.append((range(a, a + b), range(c, c + d), c))
    return found


def within(line, spans):
    return any(s[0] <= line <= s[1] for s in spans)


def ranges(lines):
    out = []
    for n in sorted(lines):
        if out and n == out[-1][1] + 1:
            out[-1][1] = n
        else:
            out.append([n, n])
    return ', '.join(str(a) if a == b else '%d-%d' % (a, b) for a, b in out)


def changed_tests(new, old, diff, all_test):
    """(the changed tests of `new`, in order; the changed test-code lines outside every test)."""
    changed, loose = set(), set()
    for before, after, at in diff:
        if after:
            for line in after:
                holding = [t for t in new.tests if t[0] <= line <= t[1]]
                changed.update(holding)
                if (not holding and line in new.code
                        and (all_test or within(line, new.regions))):
                    loose.add(line)
            continue
        holding = [t for t in new.tests if t[0] <= at < t[1]]
        if not holding and old:
            # an attribute or doc line removed from the top of a test leaves its place just above
            holding = [t for t in new.tests if t[0] == at + 1 and any(
                o[2:] == t[2:] and all(o[0] <= n <= o[1] for n in before) for o in old.tests)]
        changed.update(holding)
        if not holding and old:
            if any(n in old.code and not within(n, old.tests) and (all_test or within(n, old.regions))
                   for n in before):
                loose.add(max(at, 1))
    return sorted(changed), loose


def pick(root, base, out, err):
    base = git(root, 'merge-base', base, 'HEAD').decode().strip()
    files = changes(root, base)
    if not files:
        return 0
    tree = Tree(root)
    old_specs = ['%s:%s' % (base, old) for old, _ in files if old]
    olds = read_blobs(root, old_specs) if old_specs else {}
    for why in tree.odd:
        print('cannot tell: %s' % why, file=err)
    printed = set()
    for old_path, path in files:
        contexts = tree.contexts.get(path, [])
        new = tree.source(path)
        old = Source(olds['%s:%s' % (base, old_path)]) if old_path else None
        all_test = all(c[2] for c in contexts) if contexts else '/tests/' in path
        diff = hunks(root, base, old_path, path)
        tests, loose = changed_tests(new, old, diff, all_test)
        if tests and not contexts:
            print('cannot tell: %s: no test target reaches this file; changed tests: %s'
                  % (path, ', '.join(t[3] for t in tests)), file=err)
        for first, last in new.opaque:
            if any(first <= n <= last for _, after, _ in diff for n in after):
                print('cannot tell: %s: a changed macro (line %d) makes tests' % (path, first), file=err)
        for test in tests:
            for (package, target, harness), modules, _ in contexts:
                if not harness:
                    print('cannot tell: %s: %s %s has its own main; changed test: %s'
                          % (path, package, target, test[3]), file=err)
                    continue
                line = '%s %s %s' % (package, target, '::'.join(modules + test[2] + (test[3],)))
                if line not in printed:
                    printed.add(line)
                    print(line, file=out)
        if loose:
            print('note: %s: changed test code outside a test function is not proven (lines %s)'
                  % (path, ranges(loose)), file=err)
    return 0


# --- run ---------------------------------------------------------------------------------------

def say(text):
    print(text, flush=True)


def spawn(argv, output, errors=subprocess.STDOUT, **options):
    """A process in its own group, its output in a file."""
    with open(output, 'wb') as sink:
        return subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=sink, stderr=errors,
                                start_new_session=True, **options)


def ended(process):
    """Whether it has exited. It stays unreaped, so that its number stays its own."""
    if process.returncode is not None:
        return True
    if not hasattr(os, 'waitid'):
        return process.poll() is not None
    return os.waitid(os.P_PID, process.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is not None


def stop(process):
    """Kill a process and its whole group."""
    if process.returncode is None:  # once reaped, the number can be someone else's
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
    process.wait()


def finish(process, deadline):
    """The exit status, or None when the deadline came first. The group is gone afterwards."""
    try:
        while not ended(process):
            if clock() >= deadline:
                return None
            time.sleep(0.05)
    finally:
        stop(process)
    return process.returncode


def become_reaper():
    """Whether an orphaned descendant becomes our own child, where the cleanup can find it."""
    # were it ignored, a child's number would be free before we have reaped it
    signal.signal(signal.SIGCHLD, signal.SIG_DFL)
    try:
        prctl = ctypes.CDLL(None).prctl
    except (OSError, AttributeError):
        return False
    one, zero = ctypes.c_ulong(1), ctypes.c_ulong(0)
    return (os.path.exists('/proc/self/stat')
            and prctl(PR_SET_CHILD_SUBREAPER, one, zero, zero, zero) == 0)


def children():
    """The numbers of this process's direct children."""
    found, me = [], os.getpid()
    for entry in os.listdir('/proc') if os.path.isdir('/proc') else []:
        if entry.isdigit():
            try:
                with open('/proc/%s/stat' % entry, 'rb') as f:
                    stat = f.read()
            except OSError:
                continue
            # the name before the last `)` may hold spaces and brackets of its own
            if int(stat.rpartition(b')')[2].split()[1]) == me:
                found.append(int(entry))
    return found


def stop_all():
    """Kill and reap every child until none is left: what a killed one leaves behind comes to us."""
    # a stop that arrives now waits, so that it cannot cut the cleanup short
    held = signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGTERM})
    try:
        denied = set()  # not ours to signal (it changed its user), and waiting would never end
        while found := set(children()) - denied:
            for pid in found:
                try:
                    os.kill(pid, signal.SIGKILL)
                    os.waitpid(pid, 0)
                except PermissionError:
                    denied.add(pid)
                except (ProcessLookupError, ChildProcessError):
                    pass
    finally:
        signal.pthread_sigmask(signal.SIG_SETMASK, held)


def reap_orphans(started):
    """Reap adopted processes that have exited, and leave the status of the `started` ones.

    A zombie counts against the task limit, and a test may wait until its daemon's number is gone."""
    while hasattr(os, 'waitid'):
        try:
            seen = os.waitid(os.P_ALL, 0, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        except ChildProcessError:
            return
        if seen is None or seen.si_pid in started:  # ours is reaped on the next tick, then the rest
            return
        os.waitpid(seen.si_pid, 0)


def tail(path, lines=TAIL_LINES):
    with open(path, 'rb') as f:
        f.seek(max(0, os.path.getsize(path) - 256 * 1024))
        text = f.read().decode('utf-8', 'replace')
    return '\n'.join('    ' + line[:400] for line in text.splitlines()[-lines:])


class BuildFailed(Exception):
    pass


def cargo_build(args, logs, deadline):
    """The compiler artifacts of one cargo command, or None when the deadline came first."""
    out, err = os.path.join(logs, 'cargo.json'), os.path.join(logs, 'cargo.err')
    with open(err, 'wb') as errors:
        process = spawn([os.environ.get('CARGO', 'cargo'), *args, '--message-format=json'], out, errors)
    status = finish(process, deadline)
    if status is None:
        return None
    messages = []
    with open(out, encoding='utf-8', errors='replace') as f:
        for line in f:
            if line.startswith('{'):
                messages.append(json.loads(line))
    if status:
        for m in messages:
            if m.get('reason') == 'compiler-message' and m['message'].get('level') == 'error':
                say((m['message'].get('rendered') or m['message']['message'])[:4000])
        say(tail(err))
        raise BuildFailed('cargo %s: exit status %d' % (' '.join(args), status))
    return [m for m in messages if m.get('reason') == 'compiler-artifact' and m.get('executable')]


def build(picks, logs, deadline):
    """({(package, target): (executable, package directory)}, the rdy binary), or None at the cap."""
    rdy = None
    if any(p == QA or (p, t) == ('rdy-adapter', 'test:sync_e2e') for p, t, _ in picks):
        made = cargo_build(['build', '--release', '-p', 'rdy-cli'], logs, deadline)
        if made is None:
            return None
        rdy = next(m['executable'] for m in made if m['target']['name'] == 'rdy')
    binaries = {}
    for package in dict.fromkeys(p for p, _, _ in picks):
        args = ['test', '--no-run', '-p', package] + (['--release'] if package == QA else [])
        for target in dict.fromkeys(t for p, t, _ in picks if p == package):
            kind, _, name = target.partition(':')
            args += ['--' + kind] + ([name] if name else [])
        made = cargo_build(args, logs, deadline)
        if made is None:
            return None
        for m in made:
            if m['profile']['test']:
                kind = next((k for k in ('test', 'bin', 'example') if k in m['target']['kind']), None)
                target = '%s:%s' % (kind, m['target']['name']) if kind else 'lib'
                binaries[package, target] = (m['executable'], os.path.dirname(m['manifest_path']))
    return binaries, rdy


def unbuildable():
    """{(package, target): why} for the targets of this tree that a plain build cannot prove."""
    out = {}
    for entry in sorted(os.listdir('crates')) if os.path.isdir('crates') else []:
        try:
            with open(os.path.join('crates', entry, 'Cargo.toml'), 'rb') as f:
                manifest = tomllib.load(f)
        except FileNotFoundError:
            continue
        default = set(manifest.get('features', {}).get('default', []))
        for kind in ('bin', 'test', 'example'):
            for target in manifest.get(kind, []):
                key = (manifest['package']['name'], '%s:%s' % (kind, target['name']))
                missing = set(target.get('required-features', [])) - default
                if missing:
                    out[key] = 'the target needs the feature %s' % ', '.join(sorted(missing))
                elif not target.get('harness', True):
                    out[key] = 'the target has its own main'
    return out


def listed(executable, cwd, env, logs, deadline, ignored=False):
    out = os.path.join(logs, 'list')
    args = [executable, '--list', '--format', 'terse'] + (['--ignored'] if ignored else [])
    status = finish(spawn(args, out, subprocess.DEVNULL, cwd=cwd, env=env), deadline)
    if status is None:
        return None
    if status:
        raise BuildFailed('%s --list: exit status %d' % (executable, status))
    with open(out, encoding='utf-8', errors='replace') as f:
        return {line[:-len(': test\n')] for line in f if line.endswith(': test\n')}


def passed(status, output):
    """Exit 0 alone is not a pass: a filter that matches nothing exits 0 too."""
    with open(output, 'rb') as f:
        summaries = re.findall(rb'^test result: (\w+)\. (\d+) passed', f.read(), re.M)
    return status == 0 and bool(summaries) and summaries[-1] == (b'ok', b'1')


def skip_reason(logs, number):
    """Why a copy of the round says it skipped itself, or None when none does."""
    for n in range(number):
        with open(os.path.join(logs, 'copy%d' % n), 'rb') as f:
            found = SKIPPED.search(f.read())
        if found:
            record = found.group(1).decode('utf-8', 'replace')  # `<test>: <reason>`
            return record.partition(': ')[2] or record
    return None


def task_limit():
    """(the tasks the kernel has refused, the limit) of this process's cgroup, or None."""
    try:
        with open('/proc/self/cgroup') as f:
            folder = '/sys/fs/cgroup' + next(l[3:].rstrip('\n') for l in f if l.startswith('0::'))
        with open(folder + '/pids.events') as f:
            refused = int(dict(l.split() for l in f)['max'])
        with open(folder + '/pids.max') as f:
            return refused, f.read().strip()
    except (OSError, ValueError, KeyError, StopIteration):
        return None


def under_load(executable, name, others, cwd, env, logs, deadline, number):
    """(copies passed, [(status, output file)] of the failed ones, whether the deadline cut)."""
    rest, copies, good, bad = None, {}, 0, []

    def start_rest():
        return spawn([executable, '--exact', '--skip', name], os.path.join(logs, 'rest'),
                     cwd=cwd, env=env)

    try:
        if others:
            rest = start_rest()
        for n in range(number):
            output = os.path.join(logs, 'copy%d' % n)
            copies[spawn([executable, '--exact', name], output, cwd=cwd, env=env)] = output
        while copies:
            for process in [p for p in copies if ended(p)]:
                output = copies.pop(process)
                stop(process)
                if passed(process.returncode, output):
                    good += 1
                else:
                    bad.append((process.returncode, output))
            if copies and clock() >= deadline:
                return good, bad, True
            if copies and rest and ended(rest):
                stop(rest)
                rest = start_rest()
            reap_orphans({p.pid for p in [*copies, *([rest] if rest else [])]})
            time.sleep(0.05)
        return good, bad, False
    finally:
        for process in [*copies, *([rest] if rest else [])]:
            stop(process)
        stop_all()


def run(arguments):
    started = clock()
    lines = list(dict.fromkeys(
        line.strip() for a in arguments for line in a.splitlines() if line.strip()))
    if not lines:
        say('load proof: no test changed')
        return 0
    picks = []
    for line in lines:
        parts = line.split()
        if len(parts) != 3:
            say('load proof: not a pick line: %r' % line)
            return 2
        picks.append(tuple(parts))
    deadline = started + COMMAND_SECONDS
    blocked = unbuildable()
    wanted = [p for p in picks[:MAX_TESTS] if p[:2] not in blocked]
    if not become_reaper():
        say('load proof: a detached process cannot be found on this system')
    logs = tempfile.mkdtemp(prefix='lplog', dir='/tmp')
    proven = missed = left = 0
    used = 0.0
    told = False

    def not_proven(line, why):
        nonlocal left
        left += 1
        say('not proven %s: %s' % (line, why))

    try:
        built = build(wanted, logs, deadline)
        say('build: %.1f s' % (clock() - started))
        binaries, rdy = built if built else ({}, None)
        names = {}
        for number, (package, target, name) in enumerate(picks):
            line = lines[number]
            if number >= MAX_TESTS:
                not_proven(line, 'over the cap of %d tests' % MAX_TESTS)
                continue
            if (package, target) in blocked:
                not_proven(line, blocked[package, target])
                continue
            if built is None or clock() >= deadline:
                not_proven(line, 'the cap of %d s for the whole command' % COMMAND_SECONDS)
                continue
            if used >= TEST_SECONDS:
                not_proven(line, 'the cap of %d s of test time' % TEST_SECONDS)
                continue
            if (package, target) not in binaries:
                raise BuildFailed('the build made no test binary for %s %s' % (package, target))
            executable, cwd = binaries[package, target]
            tmp = tempfile.mkdtemp(prefix='lp', dir='/tmp')
            try:
                env = dict(os.environ, TMPDIR=tmp, CARGO_MANIFEST_DIR=cwd)
                if rdy:
                    env['RDY_BIN'] = rdy
                if executable not in names:
                    every = listed(executable, cwd, env, logs, deadline)
                    skipped = listed(executable, cwd, env, logs, deadline, ignored=True)
                    if every is None or skipped is None:
                        not_proven(line, 'the cap of %d s for the whole command' % COMMAND_SECONDS)
                        continue
                    names[executable] = (every, skipped)
                every, skipped = names[executable]
                if name not in every:
                    not_proven(line, 'the binary does not list it on this platform or with '
                               'the default features')
                    continue
                if name in skipped:
                    not_proven(line, 'the test is ignored')
                    continue
                others = len(every - skipped - {name})
                alone = '' if others else ', no other test in its binary'
                void = ''  # why the first round was void, on every later line of this test
                for copies in (COPIES, VOID_COPIES):
                    before = task_limit()
                    begin = clock()
                    end = min(deadline, begin + TEST_SECONDS - used)
                    try:
                        result, failure = under_load(
                            executable, name, others, cwd, env, logs, end, copies), None
                    except BlockingIOError as error:  # the limit can refuse our own processes too
                        result, failure = None, error
                    seconds = clock() - begin
                    used += seconds
                    after = task_limit()  # the processes of the round are stopped by now
                    rose = after[0] - before[0] if before and after else 0
                    if not (before and after) and not told:
                        told = True
                        say('load proof: the count of refused tasks cannot be read, '
                            'so a miss can also come from a task limit')
                    cut = result is not None and result[2]
                    cap = ('%d s for the whole command' % COMMAND_SECONDS if clock() >= deadline
                           else '%d s of test time' % TEST_SECONDS)
                    first = '; the first round of %d copies was void (%s)' % (COPIES, void) if void else ''
                    if rose > 0:
                        count = 'refused tasks: %d, task limit: %s' % (rose, after[1])
                        if cut:
                            not_proven(line, 'cut by the cap of %s after %.1f s, the round of %d copies '
                                       'was void (%s)%s%s' % (cap, seconds, copies, count, first, alone))
                        elif void:
                            not_proven(line, 'the round of %d copies was void too (%s)%s%s'
                                       % (copies, count, first, alone))
                        elif clock() >= deadline or used >= TEST_SECONDS:
                            not_proven(line, 'the cap of %s leaves no second round, the round of %d '
                                       'copies was void (%s)%s' % (cap, copies, count, alone))
                        else:
                            void = count
                            continue
                        break
                    if failure:
                        raise failure
                    good, bad, _ = result
                    reason = None if bad else skip_reason(logs, copies)
                    if bad:
                        missed += 1
                        say('MISSED %s %d of %d (%.1f s%s)%s'
                            % (line, good, copies, seconds, alone, first))
                        status, output = bad[0]
                        say('  one failing copy, exit status %d:' % status)
                        say(tail(output))
                    elif reason is not None:
                        not_proven(line, 'the test skipped itself: %s%s' % (reason, first))
                    elif cut:
                        not_proven(line, 'cut by the cap of %s after %.1f s, %d of %d passed%s%s'
                                   % (cap, seconds, good, copies, alone, first))
                    else:
                        proven += 1
                        say('proven %s %d of %d (%.1f s%s)%s'
                            % (line, good, copies, seconds, alone, first))
                    break
            finally:
                shutil.rmtree(tmp, ignore_errors=True)
    except BuildFailed as failure:
        say('load proof: failed: %s' % failure)
        return 1
    finally:
        stop_all()
        shutil.rmtree(logs, ignore_errors=True)
    say('load proof: %d proven, %d missed, %d not proven, %.1f s total'
        % (proven, missed, left, clock() - started))
    return 1 if missed else 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split('\n')[0])
    commands = parser.add_subparsers(dest='command', required=True)
    commands.add_parser('pick').add_argument('--base', required=True)
    commands.add_parser('run').add_argument('picks', nargs='*')
    args = parser.parse_args(argv)
    if args.command == 'pick':
        root = git('.', 'rev-parse', '--show-toplevel').decode().strip()
        return pick(root, args.base, sys.stdout, sys.stderr)
    return run(args.picks)


if __name__ == '__main__':
    # a stopped run still kills what it started
    def stopped(*_):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)  # a second stop must not cut the cleanup
        sys.exit(143)

    signal.signal(signal.SIGTERM, stopped)
    sys.exit(main())
