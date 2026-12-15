#!/usr/bin/env python3
"""Launches the gate (`cargo qa ...`) in a clean or verified warm target.

usage: gate_build.py --target-dir <new dir> [--receipt <file>] cargo qa <gate arguments...>
       gate_build.py --target-dir <owned dir> --warm-job-target cargo qa --tier release ...
       gate_build.py --target-dir <owned dir> --prune-warm-targets --warm-job-target cargo qa --tier release ...
       gate_build.py --target-dir <the first launch's dir> --retry-job-target cargo qa ... --retry-failed <report>
       gate_build.py capacity-summary --samples <csv> [--pool <json>] [--report <json>] [--out <json>]

Without --warm-job-target, each first launch builds from nothing. In warm mode a missing target is
claimed cleanly, and a target from a previously successful run of the same logical runner job is
reused only after checking source bytes, build inputs and every artifact's content and inode. Changed
or untrusted warm state refuses before Cargo. A trusted record of an unfinished or failed launch
allows a new empty claim of the same path; no earlier output is reused. Signed builds
must use a clean target, and --signed-build refuses combination with warm mode.

Before Cargo or the gate runs, a clean first launch:
  - refuses a target directory that already exists, empty or not, or that is a link or a reparse point;
  - creates the directory itself (an exclusive create), and checks that it is a plain, empty directory;
  - refuses a variable that moves the build's outputs, wraps the compiler, picks another target triple
    or overrides the gate profile, and clears the compiler wrappers that a Cargo config could name;
  - refuses a command other than `cargo qa`: no other Cargo command, toolchain or Cargo option;
  - refuses a checkout with a changed tracked file, so its commit names the source;
  - refuses a receipt path inside the target directory: the reports stay outside the compiled outputs.
Then it asks Cargo for its effective target and build directories (`cargo metadata`, which builds
nothing) and refuses any other one. The gate, its CLI, the discovery build, the env probe and the fresh
check all inherit CARGO_TARGET_DIR from here.

The first launch also creates a job-ownership record beside the target (`<target>.owner.json`, outside
the compiled outputs, created exclusively and replaced atomically). It binds the new directory to this
job (repository, workspace, run, attempt and job), the content of every source file, the toolchain, the
Cargo flags and the gate's selection, and, once the gate ends, its status and the digest of its report.
A record that cannot be written leaves the gate running and its retry refused.
An in-flight input mutation can reach Cargo; if the post-gate content check detects it, that
launch fails, records the mismatch and cannot become a warm source, even when Cargo returned zero.
After a passing warm-enabled cold gate, Cargo names the complete selected test executables using
the gate's same profile and platform tier. The helper refuses warm readiness if discovery would
rebuild after the gate, then records each binary's full `--list` and `--list --ignored` output and
counts. On reuse it re-lists every recorded binary and refuses a missing or different inventory
before launching `cargo qa`; it also checks the artifact digest again after listing.

A warm or retry launch holds a lock on `<target>.lock` (a non-blocking exclusive flock; msvcrt.locking on
Windows) from its claim to its end, and refuses a target another process holds. With `--prune-warm-targets`,
a warm launch then retires old warm targets: the directories `gate-build-<job>-<hex sha>` of the current
target's exact job, beside it. The prune runs after the launch's own checks and its lock, and before the
launch claims its target, so a full disk recovers on its own. The newest 3 and the current target stay. A
target is retired only when its lock is free and its ownership record is terminal (completed, retried or
retiring); a locked, claimed, retrying, malformed or missing record, a link or a junction is skipped and the
next one is tried. A root that is a link (as named, or once resolved) retires nothing. Each retirement marks
the record `retiring`, removes the target and then removes its record; at most 4 attempts, retired or failed,
are made per launch. The orphan `<target>.owner.json` and `<target>.lock` of an exact-job target that is gone
are removed too. The summary and any errors go to the receipt and never change the gate's status. A warm
launch that finds a `retiring` record (with any part of its directory), only a leftover empty directory
without a record, or a record without its directory (a partial retirement), clears it and builds clean.

`--retry-job-target` is the one same-job retry of the failed binaries (`--retry-failed`): it reuses the
first launch's target, and only that. Before Cargo runs it refuses a missing or changed record, another
repository, workspace, run, attempt or job, a replaced or linked directory, a source file whose content
changed (whatever its mtime or size), another toolchain, flags or selection, a report that is not the
first launch's, a first launch that passed or named no failed binary, and a second retry. A refusal
never falls back to a new target. The record allows that one retry, never a later launch.

Each launch and each refusal appends a record to the receipt (default target/qa/gate-launch.json): the
checkout commit and tree, the lockfile hash, the toolchain, the profile, features and flags, the host and
target, the target directory, its identity, the ownership record and the command. The receipt is a
diagnostic. It never allows a reuse.

`capacity-summary` reads the CPU and memory samples that the Windows gate step takes beside the gate
(one CSV row a second) and the test pool's interval (target/qa/pool-interval.json), and prints their
summary: the whole gate and the pool. Missing or failed samples are named, never hidden. It always exits 0,
so the gate's own status stays the step's.

Exit status: the gate's own status, or 2 for a refusal (the gate's status for a usage error).
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import csv
import datetime
import errno
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys

REFUSED = 2
WARM_INPUT_MISMATCH = 'the warm build inputs changed during the gate'

# Variables that would put the outputs elsewhere, run a compiler wrapper or cache, or build for another
# triple than the host.
REFUSED_VARS = ('CARGO_BUILD_TARGET_DIR', 'CARGO_BUILD_BUILD_DIR', 'CARGO_BUILD_TARGET', 'RUSTC_WRAPPER',
                'RUSTC_WORKSPACE_WRAPPER', 'CARGO_BUILD_RUSTC_WRAPPER', 'CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER')
# The gate profile inherits the release profile: an override of either changes the gate's build.
REFUSED_PREFIXES = ('CARGO_PROFILE_GATE_', 'CARGO_PROFILE_RELEASE_')
# The flags the receipt records.
FLAG_VARS = ('RUSTFLAGS', 'CARGO_ENCODED_RUSTFLAGS', 'CARGO_BUILD_RUSTFLAGS', 'RUSTDOCFLAGS', 'CARGO_INCREMENTAL',
             'CARGO_NET_OFFLINE', 'RUSTUP_TOOLCHAIN', 'CARGO_PROFILE_DEV_DEBUG', 'CARGO_PROFILE_TEST_DEBUG')


# The job-ownership record beside a first launch's target, and its format.
OWNER_SUFFIX = '.owner.json'
OWNER_TMP_SUFFIX = '.tmp'  # appended to the record's name while it is replaced
OWNER_SCHEMA = 1
# The variables of the build's environment that a retry must find unchanged: Cargo's and rustc's, and
# the C compilers and flags that build scripts read. CARGO_TARGET_DIR is the helper's own.
BUILD_ENV = re.compile(r'^(CARGO_|RUST|CC$|CC_|CXX$|CXX_|CFLAGS|CXXFLAGS|LDFLAGS|AR$|AR_)')
# The gate arguments that select what it builds and runs; a retry must name the same ones. The budget,
# the ceiling and the retry's own arguments may differ.
SELECTION_OPTIONS = ('--tier', '--platform-tier', '--only', '--focus', '--tmp-root')
SELECTION_SWITCHES = ('--deep', '--skip-perf', '--rebaseline', '--require-all', '--all-stages')
# The GitHub job identity that a retry must share with its first launch.
JOB_VARS = ('GITHUB_REPOSITORY', 'GITHUB_WORKSPACE', 'GITHUB_RUN_ID', 'GITHUB_RUN_ATTEMPT', 'GITHUB_JOB')


class Refusal(Exception):
    pass


def parse(argv):
    parser = argparse.ArgumentParser(prog='gate_build.py', description='Launch the gate in a new empty target.')
    parser.add_argument('--target-dir', required=True, help='the new target directory; it must not exist')
    parser.add_argument('--receipt', default=os.path.join('target', 'qa', 'gate-launch.json'),
                        help='the launch receipt, appended to (default target/qa/gate-launch.json)')
    parser.add_argument('--retry-job-target', action='store_true',
                        help="the one retry of this job's failed binaries, in its first launch's target")
    parser.add_argument('--warm-job-target', action='store_true',
                        help='reuse a completed, content-verified gate build for this logical runner job')
    parser.add_argument('--prune-warm-targets', action='store_true',
                        help="with --warm-job-target, retire this job's old inactive warm targets (keeps 3 and the current)")
    parser.add_argument('--signed-build', action='store_true',
                        help='require a new clean target; never reuse warm output')
    parser.add_argument('command', nargs=argparse.REMAINDER, help='cargo qa <gate arguments...>')
    args = parser.parse_args(argv)
    if args.command[:1] == ['--']:
        args.command = args.command[1:]
    return args


def option_values(command, name):
    """The values of `name` in `command` (`--name value` or `--name=value`)."""
    values = []
    for i, word in enumerate(command):
        if word == name and i + 1 < len(command):
            values.append(command[i + 1])
        elif word.startswith(name + '='):
            values.append(word[len(name) + 1:])
    return values


def selection(command):
    """What the gate arguments select: every option and switch but the budget and the retry's own."""
    picked = {name: option_values(command, name) for name in SELECTION_OPTIONS}
    picked.update({name: name in command for name in SELECTION_SWITCHES})
    return picked


def retry_report(command):
    """The report that `--retry-failed` names, or None."""
    values = option_values(command, '--retry-failed')
    return values[-1] if values else None


def env_refusals(env):
    """The variables of `env` that would move, wrap or re-profile the build, sorted."""
    found = [name for name in REFUSED_VARS if env.get(name)]
    found += [name for name in env if name.startswith(REFUSED_PREFIXES) and env[name]]
    return sorted(set(found))


def check_command(command, retry):
    if command[:2] != ['cargo', 'qa']:
        raise Refusal('only `cargo qa <gate arguments>` launches here, not `%s`' % ' '.join(command))
    named = retry_report(command) is not None or '--retry-failed' in command
    if retry and not named:
        raise Refusal('--retry-job-target is the retry of failed binaries: the command needs --retry-failed')
    if named and not retry:
        raise Refusal('--retry-failed runs only in its first launch\'s target: add --retry-job-target')


def is_link(path):
    st = os.lstat(path)
    reparse = getattr(st, 'st_file_attributes', 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT
    return stat.S_ISLNK(st.st_mode) or bool(reparse)


def target_path(requested):
    """The absolute path of the new target directory, its parent resolved."""
    path = os.path.abspath(requested)
    parent, leaf = os.path.split(path)
    if not leaf:
        raise Refusal('the target directory %s names no directory' % requested)
    return os.path.join(os.path.realpath(parent), leaf)


def refuse_existing(path):
    if os.path.lexists(path):
        kind = 'a link' if os.path.islink(path) else 'a directory' if os.path.isdir(path) else 'a file'
        raise Refusal('the target directory %s already exists (%s): every launch builds in a new empty '
                      'directory' % (path, kind))


def claim(path):
    """Creates `path` exclusively and checks that it is a plain, empty directory."""
    os.makedirs(os.path.dirname(path), exist_ok=True)
    try:
        os.mkdir(path, 0o700)
    except FileExistsError:
        raise Refusal('the target directory %s already exists: another process made it first' % path)
    if is_link(path) or not os.path.isdir(path):
        raise Refusal('the target directory %s is not a plain directory' % path)
    if os.listdir(path):
        raise Refusal('the target directory %s is not empty' % path)


def inside(path, root):
    """Whether `path` is `root` or under it, both resolved as far as they exist."""
    path, root = os.path.normcase(os.path.realpath(path)), os.path.normcase(os.path.realpath(root))
    return path == root or path.startswith(root.rstrip(os.sep) + os.sep)


def same_dir(a, b):
    return os.path.normcase(os.path.realpath(a)) == os.path.normcase(os.path.realpath(b))


def output(cmd, cwd, env):
    done = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True)
    if done.returncode != 0:
        raise Refusal('`%s` exited with %d: %s' % (' '.join(cmd), done.returncode, done.stderr.strip()[-2000:]))
    return done.stdout


def checkout(cwd, env):
    """The commit and tree of the checkout; refuses a changed tracked file."""
    git = shutil.which('git', path=env.get('PATH'))
    if git is None:
        raise Refusal('git is missing: the launch records the checkout it builds')
    sha = output([git, 'rev-parse', 'HEAD'], cwd, env).strip()
    tree = output([git, 'rev-parse', 'HEAD^{tree}'], cwd, env).strip()
    status = output([git, 'status', '--porcelain', '--untracked-files=all'], cwd, env).splitlines()
    dirty = sorted(line[3:] for line in status if not line.startswith('??'))
    untracked = sorted(line[3:] for line in status if line.startswith('??'))
    return sha, tree, dirty, untracked


def identity(path):
    """The directory's device and file number: another directory at the same path has another."""
    st = os.stat(path)
    return [st.st_dev, st.st_ino]


def target_digest(root):
    """Content and inode identities of every artifact; never follow links or special files."""
    digest = hashlib.sha256()
    def walk_error(error):
        raise Refusal('the warm target cannot be read: %s' % error)

    for base, dirs, files in os.walk(root, followlinks=False, onerror=walk_error):
        for name in sorted(dirs + files):
            path = os.path.join(base, name)
            st = os.lstat(path)
            if stat.S_ISLNK(st.st_mode) or getattr(st, 'st_file_attributes', 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT:
                raise Refusal('the warm target contains a linked artifact: %s' % path)
            if not (stat.S_ISDIR(st.st_mode) or stat.S_ISREG(st.st_mode)):
                raise Refusal('the warm target contains a special artifact: %s' % path)
            digest.update(os.fsencode(os.path.relpath(path, root)) + b'\0')
            digest.update(json.dumps([st.st_dev, st.st_ino, st.st_mode, st.st_size]).encode() + b'\0')
            if stat.S_ISREG(st.st_mode):
                try:
                    with open(path, 'rb') as f:
                        for chunk in iter(lambda: f.read(1024 * 1024), b''):
                            digest.update(chunk)
                except OSError as e:
                    raise Refusal('the warm artifact %s cannot be read: %s' % (path, e))
            digest.update(b'\n')
    return digest.hexdigest()


def trusted_owner(path):
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        raise Refusal('no warm ownership record %s' % path)
    if is_link(path) or not stat.S_ISREG(st.st_mode) or st.st_nlink != 1:
        raise Refusal('the warm ownership record %s is not a private plain file' % path)
    if os.name != 'nt' and (st.st_uid != os.getuid() or st.st_mode & 0o077):
        raise Refusal('the warm ownership record %s is not owned privately by this runner' % path)
    return read_owner(path)


def warm_command(command):
    """The full gate selection, excluding only the two clock values."""
    kept = []
    i = 0
    while i < len(command):
        word = command[i]
        if word in ('--budget-secs', '--ceiling-secs', '--tmp-root'):
            i += 2
        elif word.startswith(('--budget-secs=', '--ceiling-secs=', '--tmp-root=')):
            i += 1
        else:
            kept.append(word)
            i += 1
    return kept


def inventory_build_command(command, cwd):
    """Cargo's gate test selection, including the Windows platform-tier selection."""
    args = ['test', '--workspace']
    if option_values(command, '--platform-tier') == ['windows']:
        with open(os.path.join(cwd, 'crates', 'rdy-qa', 'gate-allowances.json'), encoding='utf-8') as f:
            keys = json.load(f)['platforms']['windows']
        packages = sorted({key.split('/')[0] for key in keys})
        tests = sorted({key.split('/')[2] for key in keys if key.split('/')[1] == 'test'})
        args = ['test']
        for package in packages:
            args.extend(['-p', package])
        args.extend(['--lib', '--bins'])
        for name in tests:
            args.extend(['--test', name])
    return args + ['--profile', 'gate', '--no-run', '--locked', '--message-format=json']


def listed_test_count(text):
    lines = text.splitlines()
    if not lines:
        # A selected custom-harness executable can exit successfully without printing
        # anything (windows_lifecycle on Unix). Keep its exact output under its name.
        return None
    summary = re.fullmatch(r'(\d+) tests?, (\d+) benchmarks?', lines[-1])
    entries = [line for line in lines[:-1] if line.endswith((': test', ': benchmark'))]
    if summary is None and not entries:
        # A non-libtest executable may ignore --list and print its own test results
        # (windows_lifecycle on Windows). Its raw output, not a claimed zero count,
        # becomes the inventory value; a changed output or artifact refuses reuse.
        return None
    if summary is None or len(entries) != int(summary[1]) + int(summary[2]):
        raise Refusal('the warm test inventory has a mismatched --list count')
    return int(summary[1])


def list_inventory(target, rows, cwd, env):
    """Re-list every selected executable, including the ignored subset, before gate execution."""
    if not isinstance(rows, list) or not rows:
        raise Refusal('the warm test inventory is missing')
    def one(row):
        if (not isinstance(row, dict) or set(row) != {'key', 'path', 'listing', 'count',
                                                     'ignored_listing', 'ignored_count'}
                or not isinstance(row.get('key'), str) or not isinstance(row.get('path'), str)
                or not isinstance(row.get('listing'), str) or not isinstance(row.get('ignored_listing'), str)
                or (row.get('count') is not None and type(row['count']) is not int)
                or (row.get('ignored_count') is not None and type(row['ignored_count']) is not int)):
            raise Refusal('the warm test inventory has an invalid binary')
        if (listed_test_count(row['listing']) != row['count']
                or listed_test_count(row['ignored_listing']) != row['ignored_count']):
            raise Refusal('the warm test inventory has an invalid count for %s' % row['key'])
        path = os.path.join(target, row['path'])
        if (os.path.isabs(row['path']) or '..' in row['path'].split(os.sep)
                or not inside(path, target) or not os.path.isfile(path) or is_link(path)):
            raise Refusal('the warm test inventory has a missing or linked binary')
        listing = output([path, '--list'], cwd, env)
        ignored = output([path, '--list', '--ignored'], cwd, env)
        return dict(key=row['key'], path=row['path'], listing=listing,
                    count=listed_test_count(listing), ignored_listing=ignored,
                    ignored_count=listed_test_count(ignored))
    # Windows process startup is expensive; use the same bounded parallel shape as the gate's listing.
    with ThreadPoolExecutor(max_workers=8) as pool:
        return list(pool.map(one, rows))


def collect_inventory(cargo, target, command, cwd, env):
    """Ask Cargo for the exact selected test executables, then list each whole harness."""
    artifacts = output([cargo] + inventory_build_command(command, cwd), cwd, env)
    rows = []
    for line in artifacts.splitlines():
        try:
            item = json.loads(line)
        except ValueError:
            continue
        if item.get('reason') != 'compiler-artifact' or item.get('profile', {}).get('test') is not True:
            continue
        if item.get('fresh') is not True:
            raise Refusal('the warm test inventory rebuilt after the passing gate')
        path = item.get('executable')
        if not path:
            continue
        path = os.path.realpath(path)
        if not inside(path, target):
            raise Refusal('the warm test inventory has a binary outside the target')
        rows.append({'key': '%s/%s/%s' % (item['package_id'], item['target']['kind'][0],
                                          item['target']['name']), 'path': os.path.relpath(path, target),
                     'listing': '', 'count': None, 'ignored_listing': '', 'ignored_count': None})
    rows.sort(key=lambda row: (row['key'], row['path']))
    if len({row['key'] for row in rows}) != len(rows):
        raise Refusal('the warm test inventory has duplicate binaries')
    return list_inventory(target, rows, cwd, env)


def inventory_digest(rows):
    return hashlib.sha256(json.dumps(rows, sort_keys=True, ensure_ascii=True).encode('utf-8')).hexdigest()


def check_warm(owner, current, target, command):
    if owner.get('state') != 'completed' or owner.get('status') != 0 or not owner.get('warm_ready'):
        raise Refusal('the warm ownership record is not a completed passing build')
    check_warm_inputs(owner, current, target, command)
    if not owner.get('artifact_digest') or owner['artifact_digest'] != target_digest(target):
        raise Refusal('the warm artifacts were missing, replaced or changed')

def check_warm_inputs(owner, current, target, command):
    """Verify ownership and build inputs even when the previous output cannot be reused."""
    if any(current['toolchain'].get(name) is None for name in ('rustc_sha256', 'cargo_sha256', 'compiler_sha256')):
        raise Refusal('the warm toolchain executable cannot be content-verified')
    for field in OWNED_FIELDS:
        expected = current[field]
        saved = owner.get(field)
        if field == 'job':
            # Runs and attempts differ; the repository, workspace and logical job must not.
            expected = {k: v for k, v in expected.items() if k not in ('GITHUB_RUN_ID', 'GITHUB_RUN_ATTEMPT')}
            saved = {k: v for k, v in saved.items() if k not in ('GITHUB_RUN_ID', 'GITHUB_RUN_ATTEMPT')} if isinstance(saved, dict) else saved
        if field == 'selection':
            # The test scratch root is per-run, not a Cargo input or a test filter.
            expected = {k: v for k, v in expected.items() if k != '--tmp-root'}
            saved = {k: v for k, v in saved.items() if k != '--tmp-root'} if isinstance(saved, dict) else saved
        if saved != expected:
            raise Refusal('the warm %s is not the verified build\'s' % field)
    if owner.get('warm_command') != warm_command(command):
        raise Refusal('the warm selection is not the verified build\'s')
    if owner.get('target_identity') != identity(target):
        raise Refusal('the warm target directory was replaced')

def clean_unready(target, owner_file, owner):
    """Discard only a still-owned plain directory before a fresh exclusive claim."""
    if (owner.get('state') not in ('claimed', 'completed', 'retrying', 'retried')
            or type(owner.get('warm_ready')) is not bool
            or (owner.get('status') is not None and type(owner['status']) is not int)):
        raise Refusal('the non-warm ownership record has an invalid launch state')
    if (is_link(target) or not os.path.isdir(target) or identity(target) != owner['target_identity']
            or trusted_owner(owner_file) != owner):
        raise Refusal('the non-warm target or ownership record changed before cleaning')
    try:
        shutil.rmtree(target)
        if os.path.lexists(target):
            raise Refusal('the non-warm target remains after cleaning')
        if trusted_owner(owner_file) != owner:
            raise Refusal('the non-warm ownership record changed while cleaning')
        os.unlink(owner_file)
        if os.path.lexists(owner_file):
            raise Refusal('the non-warm ownership record remains after cleaning')
    except OSError as e:
        raise Refusal('the non-warm target cannot be cleaned: %s' % e)


# The warm targets a pruning launch keeps besides the current one, and the most it retires at once.
PRUNE_KEEP = 3
PRUNE_LIMIT = 4
LOCK_SUFFIX = '.lock'
TERMINAL_STATES = ('completed', 'retried', 'retiring')
# What a failed non-blocking lock reports when another process holds the lock (POSIX and Windows).
LOCK_BUSY = (errno.EACCES, errno.EDEADLK, errno.EWOULDBLOCK, errno.EAGAIN)


def lock_path(target):
    return target + LOCK_SUFFIX


def try_lock(path):
    """Opens `path` and takes an exclusive lock without waiting; its descriptor, or None when another
    process holds it. The lock lasts until the descriptor closes or the process ends."""
    if os.path.lexists(path) and is_link(path):
        raise Refusal('the lock file %s is a link' % path)
    fd = os.open(path, os.O_RDWR | os.O_CREAT | getattr(os, 'O_NOFOLLOW', 0) | getattr(os, 'O_BINARY', 0), 0o600)
    try:
        if os.name == 'nt':
            import msvcrt
            msvcrt.locking(fd, msvcrt.LK_NBLCK, 1)
        else:
            import fcntl
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError as e:
        os.close(fd)
        if e.errno in LOCK_BUSY:
            return None
        raise Refusal('the lock %s failed: %s' % (path, e))
    return fd


def unlock_and_close(fd):
    """Releases a lock descriptor: Windows unlocks the byte explicitly before it closes."""
    if os.name == 'nt':
        try:
            import msvcrt
            os.lseek(fd, 0, os.SEEK_SET)
            msvcrt.locking(fd, msvcrt.LK_UNLCK, 1)
        except OSError:
            pass
    os.close(fd)


def release_lock(fd, path, remove):
    """Releases the lock on `path`, and removes the lock file when its target is gone."""
    try:
        if remove and os.name != 'nt':
            os.unlink(path)  # while held, so nobody locks a file that is about to go
    except OSError:
        pass
    unlock_and_close(fd)
    try:
        if remove and os.name == 'nt':
            os.unlink(path)
    except OSError:
        pass


def tmp_problem(owner_file):
    """Why the temporary file beside an ownership record may not be removed, or None when it is absent or a
    plain file."""
    tmp = owner_file + OWNER_TMP_SUFFIX
    if os.path.lexists(tmp) and (is_link(tmp) or not stat.S_ISREG(os.lstat(tmp).st_mode)):
        return 'the temporary ownership record is a link or not a file'
    return None


def clear_leftovers(target, owner_file):
    """Under the target's lock, before a warm launch claims: what a partly failed retirement leaves. A record
    that says `retiring` condemns its target, whatever is left of it: remove both. An empty plain target
    directory with no record, or a record whose target is gone, guards nothing either. A link is refused."""
    try:
        retiring = False
        if os.path.lexists(owner_file) and not is_link(owner_file) and stat.S_ISREG(os.lstat(owner_file).st_mode):
            try:
                retiring = read_owner(owner_file).get('state') == 'retiring'
            except Refusal:
                pass
        tmp = owner_file + OWNER_TMP_SUFFIX
        if retiring:
            if os.path.lexists(target):
                if is_link(target) or not os.path.isdir(target):
                    raise Refusal('the leftover of an earlier retirement, %s, is not a plain directory' % target)
            if tmp_problem(owner_file):
                raise Refusal('the leftover of an earlier retirement, %s, is a link or not a file' % tmp)
            if os.path.lexists(target):
                shutil.rmtree(target)
            os.unlink(owner_file)
            if os.path.lexists(tmp):
                os.unlink(tmp)
        elif not os.path.lexists(target):
            if tmp_problem(owner_file):
                raise Refusal('the leftover of an earlier retirement, %s, is a link or not a file' % tmp)
            if os.path.lexists(owner_file) and not is_link(owner_file) and os.path.isfile(owner_file):
                os.unlink(owner_file)
            if os.path.lexists(tmp):
                os.unlink(tmp)
        elif (not os.path.lexists(owner_file) and not is_link(target) and os.path.isdir(target)
                and not os.listdir(target)):
            os.rmdir(target)
    except OSError as e:
        raise Refusal('the leftover of an earlier retirement cannot be cleared: %s' % e)


def retire_target(path):
    """Retires one warm target under its own lock: the record is marked `retiring`, then the directory goes,
    then the record. A failure between leaves a `retiring` record that a later prune or warm launch finishes.
    Returns why it was skipped, or None when it is gone. Raises OSError when a removal fails."""
    owner_file = owner_path(path)
    try:
        fd = try_lock(lock_path(path))
    except (Refusal, OSError) as e:
        return 'the lock cannot be taken: %s' % e
    if fd is None:
        return 'locked by another process'
    retired = False
    try:
        if is_link(path) or not os.path.isdir(path):
            return 'a link or not a directory'
        try:
            if is_link(owner_file) or not stat.S_ISREG(os.lstat(owner_file).st_mode):
                return 'the ownership record is a link or not a file'
            owner = read_owner(owner_file)
        except FileNotFoundError:
            return 'no ownership record'
        except Refusal as e:
            return 'the ownership record is unusable: %s' % e
        if owner.get('state') not in TERMINAL_STATES:
            return 'the ownership record is %s, not terminal' % (owner.get('state'),)
        if owner.get('state') != 'retiring':
            # A plain file left by an earlier crash mid-write would make the exclusive create fail for good.
            if tmp_problem(owner_file):
                return tmp_problem(owner_file)
            if os.path.lexists(owner_file + OWNER_TMP_SUFFIX):
                os.unlink(owner_file + OWNER_TMP_SUFFIX)
            write_owner(owner_file, dict(owner, state='retiring'), create=False)
        shutil.rmtree(path)
        if os.path.lexists(path):
            raise OSError('the target remains after removal')
        os.unlink(owner_file)
        retired = True
        return None
    finally:
        release_lock(fd, lock_path(path), retired)


def owner_state(path):
    """The state in the target's ownership record, or None when it is missing, linked or unusable."""
    owner_file = owner_path(path)
    try:
        if is_link(owner_file) or not stat.S_ISREG(os.lstat(owner_file).st_mode):
            return None
        return read_owner(owner_file).get('state')
    except (OSError, Refusal):
        return None


def clean_orphan(root, name):
    """Removes the `.owner.json` and `.lock` of the exact-job target `name` whose directory is gone, under its
    lock. Returns why it was skipped, or None when cleaned. Raises OSError when a removal fails."""
    path = os.path.join(root, name)
    try:
        fd = try_lock(lock_path(path))
    except Refusal as e:
        return 'the lock cannot be taken: %s' % e
    if fd is None:
        return 'locked by another process'
    cleaned = False
    try:
        if os.path.lexists(path):
            return 'the target is there'
        owner_file = owner_path(path)
        found = [f for f in (owner_file, owner_file + OWNER_TMP_SUFFIX) if os.path.lexists(f)]
        if any(is_link(f) or not stat.S_ISREG(os.lstat(f).st_mode) for f in found):
            return 'the orphan ownership record is a link or not a file'
        for f in found:
            os.unlink(f)
        cleaned = True
        return None
    finally:
        release_lock(fd, lock_path(path), cleaned)


def prune_warm_targets(target, raw_root=None):
    """Retires old inactive warm targets of the current target's exact job, in its parent directory.
    Keeps the newest PRUNE_KEEP and the current one; makes at most PRUNE_LIMIT attempts (a failed removal
    counts, a skip does not), oldest first. `raw_root` is the parent as named, before its links were resolved.
    Returns a summary for the receipt: kept, retired, skipped (name and reason), errors and the number not yet
    looked at."""
    root, current = os.path.split(target)
    match = re.fullmatch(r'gate-build-(.+)-[0-9a-f]{40,64}', current)
    summary = {'root': root, 'job': match and match.group(1), 'kept': [current], 'retired': [], 'skipped': [],
               'errors': [], 'remaining': 0}
    if match is None:
        summary['errors'].append('the current target %s is not a gate-build-<job>-<sha> directory' % current)
        return summary
    try:
        for named in (raw_root, root):
            if named and os.path.lexists(named) and is_link(named):
                raise OSError('the root %s is a link' % named)
        names = os.listdir(root)
    except OSError as e:
        summary['errors'].append('the root cannot be read: %s' % e)
        return summary
    job = re.escape(match.group(1))
    exact = re.compile(r'gate-build-%s-[0-9a-f]{40,64}' % job)
    suffixes = '|'.join(re.escape(x) for x in (OWNER_SUFFIX + OWNER_TMP_SUFFIX, OWNER_SUFFIX, LOCK_SUFFIX))
    sidecar = re.compile(r'(gate-build-%s-[0-9a-f]{40,64})(?:%s)' % (job, suffixes))
    orphans = set()
    for name in names:
        side = sidecar.fullmatch(name)
        if side and side.group(1) != current and not os.path.lexists(os.path.join(root, side.group(1))):
            orphans.add(side.group(1))
    for name in sorted(orphans):
        try:
            reason = clean_orphan(root, name)
        except OSError as e:
            summary['errors'].append('%s: %s' % (name, e))
            continue
        if reason is not None:
            summary['skipped'].append({'name': name, 'reason': 'orphan record or lock: %s' % reason})
    found = []
    for name in sorted(names):
        if name == current or not exact.fullmatch(name):
            continue
        path = os.path.join(root, name)
        try:
            st = os.lstat(path)
            if is_link(path) or not stat.S_ISDIR(st.st_mode):
                summary['skipped'].append({'name': name, 'reason': 'a link, a junction or not a directory'})
                continue
            recent = st.st_mtime_ns
            try:
                recent = max(recent, os.lstat(owner_path(path)).st_mtime_ns)
            except OSError:
                pass
            if owner_state(path) == 'retiring':
                recent = 0  # already condemned by an earlier attempt: it keeps no slot among the newest
        except OSError as e:
            summary['errors'].append('%s: %s' % (name, e))
            continue
        found.append((recent, name))
    found.sort(reverse=True)  # newest first; equal times, the greater name is the newer
    summary['kept'] += [name for _, name in found[:PRUNE_KEEP]]
    candidates = [name for _, name in found[PRUNE_KEEP:]][::-1]  # the oldest first
    attempts = 0
    for i, name in enumerate(candidates):
        if attempts >= PRUNE_LIMIT:
            summary['remaining'] = len(candidates) - i
            break
        try:
            reason = retire_target(os.path.join(root, name))
        except OSError as e:
            attempts += 1
            summary['errors'].append('%s: %s' % (name, e))
            continue
        if reason is None:
            attempts += 1
            summary['retired'].append(name)
        else:
            summary['skipped'].append({'name': name, 'reason': reason})
    return summary


def source_digest(cwd, env, exclude):
    """The sha256 of the content of every tracked and untracked (not ignored) file of the checkout, by
    path: Git's cached stat information, mtimes and sizes play no part. Files under `exclude` (the owned
    target, reports and temporary outputs) are left out."""
    git = shutil.which('git', path=env.get('PATH'))
    if git is None:
        raise Refusal('git is missing: the launch records the source it builds')
    listed = subprocess.run([git, 'ls-files', '-z', '--cached', '--others', '--exclude-standard'], cwd=cwd,
                            env=env, capture_output=True)
    if listed.returncode != 0:
        raise Refusal('`git ls-files` exited with %d' % listed.returncode)
    digest = hashlib.sha256()
    for name in sorted(set(p for p in listed.stdout.split(b'\0') if p)):
        path = os.path.join(cwd, os.fsdecode(name))
        if os.path.islink(path):
            # Git hashes the link text, but Cargo reads the target. A target outside this checkout
            # (or in a skipped output directory) is never a verified source input.
            if not inside(path, cwd) or any(inside(path, root) for root in exclude):
                raise Refusal('the checkout has an external source link: %s' % os.fsdecode(name))
        if any(inside(path, root) for root in exclude):
            continue
        digest.update(name + b'\0')
        if os.path.islink(path):
            digest.update(b'link\0' + os.fsencode(os.readlink(path)))
            if not os.path.isfile(path):
                raise Refusal('the checkout has an unreadable source link: %s' % os.fsdecode(name))
            with open(path, 'rb') as f:
                digest.update(b'content\0' + hashlib.sha256(f.read()).digest())
        elif os.path.isfile(path):
            with open(path, 'rb') as f:
                digest.update(b'file\0' + hashlib.sha256(f.read()).digest())
        else:
            digest.update(b'missing')
        digest.update(b'\n')
    return digest.hexdigest()


def build_env(env):
    return {name: env[name] for name in sorted(env) if BUILD_ENV.match(name) and name != 'CARGO_TARGET_DIR'}

def cargo_configuration(cwd, env):
    """Digest Cargo's per-directory and home config inputs, including absent files.

    Cargo reads config.toml (or the older config) from .cargo in each parent and from
    CARGO_HOME. Record both names: adding a previously absent file changes this identity.
    No configuration contents or paths are written to the receipt or refusal text.
    """
    home = os.path.abspath(os.path.expanduser(env.get('CARGO_HOME') or '~/.cargo'))
    dirs = [home]
    parent = os.path.realpath(cwd)
    while True:
        dirs.append(os.path.join(parent, '.cargo'))
        above = os.path.dirname(parent)
        if above == parent:
            break
        parent = above
    inputs = []
    for directory in dirs:
        for name in ('config', 'config.toml'):
            path = os.path.join(directory, name)
            if not os.path.lexists(path):
                digest = None
            else:
                if is_link(path) or not stat.S_ISREG(os.stat(path).st_mode):
                    raise Refusal('Cargo configuration is not a plain file')
                digest = sha256_of(path)
                if digest is None:
                    raise Refusal('Cargo configuration cannot be read')
            inputs.append([os.path.normcase(os.path.realpath(path)), digest])
    return hashlib.sha256(json.dumps(inputs, sort_keys=True).encode('utf-8')).hexdigest()

def verify_gate_inputs(cwd, env, target, current):
    """Recheck the warm build inputs after Cargo; stat and mtimes are not evidence."""
    toolchain = current['toolchain']
    if (cargo_configuration(cwd, env) != current['cargo_configuration']
            or source_digest(cwd, env, [target, os.path.join(cwd, 'target')]) != current['source_digest']
            or sha256_of(os.path.join(cwd, 'Cargo.lock')) != current['lockfile_sha256']
            or build_env(env) != current['build_env']
            or sha256_of(toolchain['cargo_path']) != toolchain['cargo_sha256']
            or sha256_of(toolchain['rustc_path']) != toolchain['rustc_sha256']
            or sha256_of(os.path.join(toolchain['sysroot'], 'bin',
                                      'rustc.exe' if os.name == 'nt' else 'rustc')) != toolchain['compiler_sha256']):
        raise Refusal(WARM_INPUT_MISMATCH)


def owner_path(target):
    return target + OWNER_SUFFIX


def write_owner(path, record, create):
    """Creates the ownership record exclusively, or replaces it atomically."""
    text = json.dumps(record, indent=2, sort_keys=True) + '\n'
    if create:
        with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), 'w', encoding='utf-8') as f:
            f.write(text)
        return
    tmp = path + OWNER_TMP_SUFFIX
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    # Only a temporary file this call created is removed on failure, never one someone else made.
    try:
        with os.fdopen(fd, 'w', encoding='utf-8') as f:  # closed before the unlink below
            fd = None
            f.write(text)
        os.replace(tmp, path)
    except BaseException:
        if fd is not None:
            try:
                os.close(fd)
            except OSError:
                pass
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def read_owner(path):
    try:
        with open(path, encoding='utf-8') as f:
            record = json.load(f)
    except FileNotFoundError:
        raise Refusal('no job-ownership record %s: only the first launch of this job may be retried in '
                      'its target' % path)
    except (OSError, ValueError) as e:
        raise Refusal('the job-ownership record %s cannot be read: %s' % (path, e))
    if not isinstance(record, dict) or record.get('schema') != OWNER_SCHEMA:
        raise Refusal('the job-ownership record %s is not a schema %d record' % (path, OWNER_SCHEMA))
    return record


def failed_binaries(report):
    with open(report, encoding='utf-8') as f:
        names = json.load(f).get('failed_binaries')
    return names if isinstance(names, list) else []


def host_of(rustc_vv):
    match = re.search(r'^host: (\S+)$', rustc_vv, re.M)
    return match.group(1) if match else None


def qa_alias(cwd):
    """The `qa` alias of the checkout's .cargo/config.toml, as written."""
    path = os.path.join(cwd, '.cargo', 'config.toml')
    try:
        with open(path, encoding='utf-8') as f:
            text = f.read()
    except OSError:
        return None
    match = re.search(r'^qa = "([^"]*)"$', text, re.M)
    return match.group(1) if match else None


def alias_option(alias, name):
    words = (alias or '').split()
    return [words[i + 1] for i, word in enumerate(words[:-1]) if word == name]


def sha256_of(path):
    try:
        with open(path, 'rb') as f:
            return hashlib.sha256(f.read()).hexdigest()
    except OSError:
        return None


def write_receipt(path, record, index=None):
    """Appends `record` to the receipt, or replaces the record at `index`; returns its index. A receipt
    that cannot be written is reported and never stops the gate."""
    try:
        os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
        try:
            with open(path, encoding='utf-8') as f:
                doc = json.load(f)
        except FileNotFoundError:
            doc = {'launches': []}
        launches = doc.setdefault('launches', [])
        if index is None or index >= len(launches):
            launches.append(record)
            index = len(launches) - 1
        else:
            launches[index] = record
        tmp = path + '.tmp'
        with open(tmp, 'w', encoding='utf-8') as f:
            json.dump(doc, f, indent=2, sort_keys=True)
            f.write('\n')
        os.replace(tmp, path)
    except (OSError, ValueError, AttributeError) as e:
        print('gate_build: could not write the receipt %s: %s' % (path, e), file=sys.stderr)
    return index


def now_text():
    return datetime.datetime.now(datetime.timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')


# The fields of the ownership record that a retry recomputes and must find unchanged.
OWNED_FIELDS = ('target_dir', 'workspace', 'job', 'checkout_sha', 'source_tree', 'source_digest', 'toolchain',
                'host', 'qa_alias', 'build_env', 'cargo_configuration', 'selection', 'lockfile_sha256')


def check_retry(owner, current, report):
    """Refuses a retry that is not the one retry of this job's failed first launch."""
    for field in OWNED_FIELDS:
        if owner.get(field) != current.get(field):
            raise Refusal('the retry\'s %s is not its first launch\'s: %s, not %s'
                          % (field, json.dumps(current.get(field), sort_keys=True)[:300],
                             json.dumps(owner.get(field), sort_keys=True)[:300]))
    if owner.get('retries') != 0 or owner.get('state') != 'completed':
        raise Refusal('the first launch is %s with %s retries: a job retries once, after its first launch ends'
                      % (owner.get('state'), owner.get('retries')))
    if not isinstance(owner.get('status'), int) or owner['status'] == 0:
        raise Refusal('the first launch ended with status %s: only a failed launch is retried' % owner.get('status'))
    if report is None or not same_dir(report, owner.get('report') or ''):
        raise Refusal('--retry-failed names %s, not the first launch\'s report %s' % (report, owner.get('report')))
    digest = sha256_of(report)
    if digest is None or digest != owner.get('report_sha256'):
        raise Refusal('the report %s is not the one the first launch wrote' % report)
    try:
        failed = failed_binaries(report)
    except (OSError, ValueError, AttributeError) as e:
        raise Refusal('the report %s cannot be read: %s' % (report, e))
    if not failed:
        raise Refusal('the report %s names no failed binary to retry' % report)
    return failed


def launch(args, env=None, cwd=None):
    held = []
    try:
        return launch_locked(args, env, cwd, held)
    finally:
        for fd in held:
            unlock_and_close(fd)


def launch_locked(args, env, cwd, held):
    env = dict(os.environ if env is None else env)
    cwd = os.getcwd() if cwd is None else cwd
    retry = bool(getattr(args, 'retry_job_target', False))
    warm = bool(getattr(args, 'warm_job_target', False))
    reused = False
    clean_after_unready = False
    receipt = os.path.abspath(os.path.join(cwd, args.receipt))
    command = list(args.command)
    record = {'started_at': now_text(), 'mode': 'retry' if retry else 'first',
              'cwd': cwd, 'command': command, 'requested_target_dir': args.target_dir,
              'inherited_target_dir': env.get('CARGO_TARGET_DIR'), 'refusal': None, 'status': None}
    owner = None
    try:
        # The parent as named, before target_path resolves its links: a pruning launch refuses a linked root.
        raw_root = os.path.dirname(os.path.abspath(os.path.join(cwd, args.target_dir)))
        target = target_path(os.path.join(cwd, args.target_dir))
        owner_file = owner_path(target)
        record.update(target_dir=target, owner_record=owner_file)
        if retry and warm:
            raise Refusal('a failed-binary retry cannot be a cross-run warm launch')
        if args.signed_build and warm:
            raise Refusal('a signed build is clean-only: no warm target may be used')
        if warm and ('--tier' not in command or option_values(command, '--tier') != ['release']):
            raise Refusal('warm reuse is only for the release gate')
        if getattr(args, 'prune_warm_targets', False) and not warm:
            raise Refusal('--prune-warm-targets needs --warm-job-target')
        if warm or retry:
            # Held to the end of this launch: claim, warm use, retry and prune of this target.
            fd = try_lock(lock_path(target))
            if fd is None:
                raise Refusal('the target %s is held by another process (lock %s)' % (target, lock_path(target)))
            held.append(fd)
        def refuse_claimed():
            refuse_existing(target)
            if os.path.lexists(owner_file):
                raise Refusal('the job-ownership record %s already exists: every first launch claims a new '
                              'target' % owner_file)

        if not warm and not retry:
            refuse_claimed()
        check_command(command, retry)
        leaks = env_refusals(env)
        if leaks:
            raise Refusal('%s would move, wrap or re-profile the gate build: unset %s'
                          % (', '.join(leaks), 'it' if len(leaks) == 1 else 'them'))
        if inside(receipt, target):
            raise Refusal('the receipt %s is inside the target directory %s' % (receipt, target))
        cargo = shutil.which('cargo', path=env.get('PATH'))
        rustc = shutil.which('rustc', path=env.get('PATH'))
        if cargo is None or rustc is None:
            raise Refusal('cargo or rustc is missing from PATH')
        if warm:
            if getattr(args, 'prune_warm_targets', False):
                # Before the claim, so a full disk can recover: a launch that cannot claim has still made room.
                try:
                    record['prune'] = prune_warm_targets(target, raw_root=raw_root)
                except Exception as e:  # the cleanup never changes the gate's status
                    record['prune'] = {'error': '%s: %s' % (type(e).__name__, e)}
            clear_leftovers(target, owner_file)
            reused = os.path.lexists(target)
            if not reused:
                refuse_claimed()
        if retry or reused:
            owner = trusted_owner(owner_file) if reused else read_owner(owner_file)
            if not os.path.lexists(target) or is_link(target) or not os.path.isdir(target):
                raise Refusal('the target directory %s is gone or not a plain directory' % target)
            if identity(target) != owner.get('target_identity'):
                raise Refusal('the target directory %s was replaced since its first launch' % target)
        else:
            claim(target)
        record['target_identity'] = identity(target)
        # Cargo reads CARGO_TARGET_DIR before any config's build.target-dir, and an empty wrapper
        # variable switches off a wrapper that a config names.
        env['CARGO_TARGET_DIR'] = target
        env['RUSTC_WRAPPER'] = ''
        env['RUSTC_WORKSPACE_WRAPPER'] = ''
        configuration = cargo_configuration(cwd, env)
        if (owner is not None and owner.get('workspace') == os.path.realpath(cwd)
                and owner.get('cargo_configuration') != configuration):
            raise Refusal('the cargo configuration is not the verified build\'s')
        sha, tree, dirty, untracked = checkout(cwd, env)
        record.update(checkout_sha=sha, source_tree=tree, dirty=dirty, untracked=len(untracked))
        if dirty:
            raise Refusal('the checkout has changed tracked files, so commit %s does not name the source: %s'
                          % (sha, ', '.join(dirty[:20])))
        sources = source_digest(cwd, env, [target, os.path.join(cwd, 'target')])
        rustc_vv = output([rustc, '-vV'], cwd, env)
        sysroot = output([rustc, '--print', 'sysroot'], cwd, env).strip()
        compiler = os.path.join(sysroot, 'bin', 'rustc.exe' if os.name == 'nt' else 'rustc')
        alias = qa_alias(cwd)
        host = host_of(rustc_vv)
        report = os.path.join(os.path.realpath(cwd), 'target', 'qa', 'report.json')
        current = {'target_dir': target, 'workspace': os.path.realpath(cwd),
                   'job': {name: env.get(name) for name in JOB_VARS}, 'checkout_sha': sha, 'source_tree': tree,
                   'source_digest': sources,
                   'toolchain': {'rustc': rustc_vv.strip(), 'cargo': output([cargo, '-V'], cwd, env).strip(),
                                 'rustc_path': os.path.realpath(rustc), 'rustc_sha256': sha256_of(rustc),
                                 'sysroot': sysroot, 'compiler_sha256': sha256_of(compiler),
                                 'cargo_path': os.path.realpath(cargo), 'cargo_sha256': sha256_of(cargo)},
                   'host': host, 'qa_alias': alias, 'build_env': build_env(env),
                   'cargo_configuration': configuration, 'selection': selection(command),
                   'lockfile_sha256': sha256_of(os.path.join(cwd, 'Cargo.lock'))}
        record.update(toolchain=current['toolchain'], host=host, target=host, qa_alias=alias,
                      profile=(alias_option(alias, '--profile') or [None])[-1],
                      features=alias_option(alias, '--features'),
                      flags={name: env[name] for name in FLAG_VARS if name in env},
                      lockfile_sha256=current['lockfile_sha256'], source_digest=current['source_digest'],
                      job=current['job'])
        metadata = output([cargo, 'metadata', '--format-version', '1', '--no-deps', '--offline'], cwd, env)
        try:
            meta = json.loads(metadata)
            effective = meta['target_directory']
        except (ValueError, KeyError, TypeError):
            raise Refusal('`cargo metadata` gave no target directory')
        record['effective_target_dir'] = effective
        if not same_dir(effective, target):
            raise Refusal('Cargo\'s effective target directory is %s, not the new %s' % (effective, target))
        build_dir = meta.get('build_directory')
        record['effective_build_dir'] = build_dir
        if build_dir and not inside(build_dir, target):
            raise Refusal('Cargo\'s build directory is %s, outside the target %s' % (build_dir, target))
        if retry:
            named = retry_report(command)
            failed = check_retry(owner, current, None if named is None else os.path.join(cwd, named))
            record['retried_binaries'] = failed
            # The one retry is spent before Cargo starts, so no second retry can follow this one.
            owner.update(retries=1, state='retrying', retry_started_at=now_text())
            try:
                write_owner(owner_file, owner, create=False)
            except OSError as e:
                raise Refusal('the job-ownership record %s cannot be updated: %s' % (owner_file, e))
        elif reused:
            if owner.get('state') != 'completed' or owner.get('status') != 0 or not owner.get('warm_ready'):
                check_warm_inputs(owner, current, target, command)
                clean_unready(target, owner_file, owner)
                claim(target)
                reused = False
                clean_after_unready = True
                record['target_identity'] = identity(target)
                record['clean_after_unready'] = True
                record['mode'] = 'warm-clean-after-unready'
            else:
                check_warm(owner, current, target, command)
        if reused and not retry:
            inventory = owner.get('test_inventory') if owner is not None else None
            if (not isinstance(inventory, list) or not inventory
                    or owner.get('test_inventory_count') != len(inventory)
                    or owner.get('test_inventory_sha256') != inventory_digest(inventory)):
                raise Refusal('the warm test inventory record is missing or corrupt')
            if list_inventory(target, inventory, cwd, env) != inventory:
                raise Refusal('the warm test inventory differs from the passing build')
            if owner['artifact_digest'] != target_digest(target):
                raise Refusal('the warm artifacts changed while listing the test inventory')
            if cargo_configuration(cwd, env) != configuration or sources != source_digest(
                    cwd, env, [target, os.path.join(cwd, 'target')]):
                raise Refusal('the warm build inputs changed while listing the test inventory')
            record['mode'] = 'warm-reuse'
            print('gate_build: warm inventory: %d binaries; unusable --list: %s'
                  % (len(inventory), ', '.join(row['key'] for row in inventory if row['count'] is None
                                                or row['ignored_count'] is None) or 'none'), flush=True)
        elif not retry and os.listdir(target):
            raise Refusal('the target directory %s is not empty before the launch' % target)
        elif warm and not retry and not clean_after_unready:
            record['mode'] = 'warm-cold'
    except (Refusal, OSError) as e:
        record['refusal'] = str(e)
        write_receipt(receipt, record)
        print('gate_build: refused: %s' % e, file=sys.stderr)
        return REFUSED
    if not retry:
        owner = dict(current, schema=OWNER_SCHEMA, target_identity=record['target_identity'], command=command,
                     state='claimed', status=None, report=report, report_sha256=None, retries=0,
                     claimed_at=record['started_at'], warm_ready=False,
                     warm_command=warm_command(command) if warm else None, artifact_digest=None,
                     test_inventory=None, test_inventory_count=None, test_inventory_sha256=None)
        try:
            write_owner(owner_file, owner, create=not reused)
        except OSError as e:
            if reused:
                record['refusal'] = 'the warm ownership record %s cannot be claimed: %s' % (owner_file, e)
                write_receipt(receipt, record)
                print('gate_build: refused: %s' % record['refusal'], file=sys.stderr)
                return REFUSED
            # Fail closed: the gate runs, and its retry is refused for want of the record.
            print('gate_build: no job-ownership record %s (%s): this launch cannot be retried in its target'
                  % (owner_file, e), file=sys.stderr)
            owner = None
            record['owner_record'] = None
    index = write_receipt(receipt, record)
    where = 'its first launch\'s target' if retry else 'the verified warm target' if reused else 'the new empty target'
    print('gate_build: %s in %s %s, at %s' % (' '.join(command), where, target, sha), flush=True)
    status = subprocess.call([cargo] + command[1:], cwd=cwd, env=env)
    if status < 0:
        status = 128 - status
    def input_mismatch():
        nonlocal status
        if record['refusal'] is None:
            print('gate_build: refused: %s' % WARM_INPUT_MISMATCH, file=sys.stderr)
        record['refusal'] = WARM_INPUT_MISMATCH
        status = status or REFUSED
        record['status'] = status
        if owner is not None:
            owner['status'] = status

    # A gate that ran against changed inputs cannot pass, even if Cargo exits zero. Check
    # before discovery (which itself invokes Cargo), then again after discovery. A failing
    # child keeps its own nonzero exit status, but the receipt still names the mismatch.
    if warm:
        try:
            verify_gate_inputs(cwd, env, target, current)
        except (OSError, Refusal):
            input_mismatch()
    record['status'] = status
    if owner is not None:
        if retry:
            owner.update(state='retried', retry_status=status, retry_ended_at=now_text())
        else:
            owner.update(state='completed', status=status, report_sha256=sha256_of(report), ended_at=now_text())
            if warm and status == 0:
                inventory_ready = False
                try:
                    inventory = collect_inventory(cargo, target, command, cwd, env)
                    owner['test_inventory'] = inventory
                    owner['test_inventory_count'] = len(owner['test_inventory'])
                    owner['test_inventory_sha256'] = inventory_digest(owner['test_inventory'])
                    owner['artifact_digest'] = target_digest(target)
                    print('gate_build: warm inventory: %d binaries; unusable --list: %s'
                          % (len(inventory), ', '.join(row['key'] for row in inventory if row['count'] is None
                                                        or row['ignored_count'] is None) or 'none'), flush=True)
                    inventory_ready = True
                except (OSError, Refusal) as e:
                    print('gate_build: warm inventory or artifacts cannot be recorded: %s' % e,
                          file=sys.stderr)
                try:
                    verify_gate_inputs(cwd, env, target, current)
                except (OSError, Refusal):
                    input_mismatch()
                else:
                    owner['warm_ready'] = inventory_ready
        try:
            write_owner(owner_file, owner, create=False)
        except OSError as e:
            print('gate_build: could not update the job-ownership record %s: %s' % (owner_file, e), file=sys.stderr)
    write_receipt(receipt, record, index)
    return status


# The columns of a capacity sample row: the time, the total CPU busy percent, physical memory used,
# total and free (bytes), the paging file's use (percent), the disks' queue, and an error text.
SAMPLE_COLUMNS = ('unix', 'cpu_percent', 'used_bytes', 'total_bytes', 'free_bytes', 'pagefile_percent',
                  'disk_queue', 'error')


def read_samples(path):
    """The good sample rows of the CSV at `path` and the sampling failures, each named."""
    rows, failures = [], []
    try:
        with open(path, newline='', encoding='utf-8-sig') as f:
            reader = csv.DictReader(f)
            if reader.fieldnames is None or [c for c in SAMPLE_COLUMNS if c not in reader.fieldnames]:
                return [], ['the samples %s have no header %s' % (path, ','.join(SAMPLE_COLUMNS))]
            for n, row in enumerate(reader, start=2):
                if (row.get('error') or '').strip():
                    failures.append('line %d: %s' % (n, row['error'].strip()))
                    continue
                try:
                    sample = {c: float(row[c]) for c in SAMPLE_COLUMNS[:-1] if (row.get(c) or '').strip()}
                except ValueError:
                    failures.append('line %d: not a number: %s'
                                    % (n, ','.join(row.get(c) or '' for c in SAMPLE_COLUMNS)))
                    continue
                sample['line'] = n
                rows.append(sample)
    except OSError as e:
        return [], ['the samples %s cannot be read: %s' % (path, e)]
    required = ('unix', 'used_bytes', 'total_bytes')
    for row in rows:
        missing = [c for c in required if c not in row]
        if missing:
            failures.append('line %d: no %s' % (row['line'], ', '.join(missing)))
    rows = [r for r in rows if all(c in r for c in required)]
    # a counter the machine does not serve reads empty on every row: name it once
    for c in ('cpu_percent', 'free_bytes', 'pagefile_percent', 'disk_queue'):
        gaps = sum(1 for r in rows if c not in r)
        if gaps:
            failures.append('%d of %d samples have no %s' % (gaps, len(rows), c))
    return rows, failures


def summarize(rows):
    if not rows:
        return None
    cpu = [r['cpu_percent'] for r in rows if 'cpu_percent' in r]
    used = [r['used_bytes'] for r in rows]
    total = max(r['total_bytes'] for r in rows)
    free = [r['free_bytes'] for r in rows if 'free_bytes' in r]
    page = [r['pagefile_percent'] for r in rows if 'pagefile_percent' in r]
    disk = [r['disk_queue'] for r in rows if 'disk_queue' in r]
    return {'samples': len(rows), 'first_unix': rows[0]['unix'], 'last_unix': rows[-1]['unix'],
            'cpu_mean_percent': round(sum(cpu) / len(cpu), 1) if cpu else None,
            'cpu_peak_percent': round(max(cpu), 1) if cpu else None,
            'memory_peak_used_bytes': int(max(used)), 'memory_total_bytes': int(total),
            'memory_peak_used_percent': round(100.0 * max(used) / total, 1) if total else None,
            'memory_min_available_bytes': int(min(free)) if free else None,
            'pagefile_peak_percent': round(max(page), 1) if page else None,
            'disk_queue_peak': round(max(disk), 1) if disk else None}


def capacity_summary(samples, pool=None, report=None):
    """The summary of the capacity samples: the whole gate's and the test pool's (the samples whose time
    is inside the pool's interval), and every sampling failure. Returns (lines, data)."""
    rows, failures = read_samples(samples)
    rows.sort(key=lambda r: r['unix'])
    data = {'samples_file': samples, 'failures': failures, 'gate': summarize(rows), 'pool': None,
            'pool_interval': None, 'heavy_areas': None}
    if pool:
        try:
            with open(pool, encoding='utf-8') as f:
                interval = json.load(f)
            start, end = float(interval['start_unix']), float(interval['end_unix'])
            data['pool_interval'] = interval
            data['pool'] = summarize([r for r in rows if start <= r['unix'] <= end])
        except (OSError, ValueError, KeyError, TypeError) as e:
            failures.append('the pool interval %s cannot be read: %s' % (pool, e))
    if report:
        try:
            with open(report, encoding='utf-8') as f:
                binaries = json.load(f)['timing']['binaries']
            data['heavy_areas'] = {key: secs for key, secs in binaries if key.startswith('rdy-qa/test/')}
        except (OSError, ValueError, KeyError, TypeError) as e:
            failures.append('the report %s has no binary times: %s' % (report, e))

    def text(name, summary):
        if summary is None:
            return 'capacity: %s: no samples' % name
        mem = summary['memory_min_available_bytes']
        cpu = ('CPU unknown' if summary['cpu_mean_percent'] is None
               else 'CPU mean %.1f %% peak %.1f %%' % (summary['cpu_mean_percent'], summary['cpu_peak_percent']))
        return ('capacity: %s: %d samples, %s, memory peak %d of %d bytes (%s %%), '
                'least available %s bytes, paging file peak %s %%, disk queue peak %s'
                % (name, summary['samples'], cpu,
                   summary['memory_peak_used_bytes'], summary['memory_total_bytes'],
                   summary['memory_peak_used_percent'], 'unknown' if mem is None else mem,
                   summary['pagefile_peak_percent'], summary['disk_queue_peak']))

    lines = [text('whole gate', data['gate'])]
    if data['pool_interval'] is not None:
        i = data['pool_interval']
        lines.append('capacity: test pool %.1f s, %s binaries, %s rdy-qa areas at once'
                     % (float(i['end_unix']) - float(i['start_unix']), i.get('binaries'), i.get('heavy_cap')))
        lines.append(text('test pool', data['pool']))
    else:
        lines.append('capacity: test pool: no interval')
    for key, secs in sorted((data['heavy_areas'] or {}).items(), key=lambda kv: -kv[1]):
        lines.append('capacity: %s %.1f s' % (key, secs))
    lines.append('capacity: %d sampling failures%s' % (len(failures), ''.join('\n  ' + f for f in failures)))
    return lines, data


def capacity_main(argv):
    parser = argparse.ArgumentParser(prog='gate_build.py capacity-summary',
                                     description='Summarize the Windows gate\'s capacity samples.')
    parser.add_argument('--samples', required=True)
    parser.add_argument('--pool')
    parser.add_argument('--report')
    parser.add_argument('--out')
    args = parser.parse_args(argv)
    try:
        lines, data = capacity_summary(args.samples, args.pool, args.report)
    except Exception as e:  # the summary never changes the gate's status
        print('capacity: the summary failed: %s' % e, flush=True)
        return 0
    print('\n'.join(lines), flush=True)
    if args.out:
        try:
            os.makedirs(os.path.dirname(os.path.abspath(args.out)), exist_ok=True)
            with open(args.out, 'w', encoding='utf-8') as f:
                json.dump(data, f, indent=2, sort_keys=True)
                f.write('\n')
        except OSError as e:
            print('capacity: %s not written: %s' % (args.out, e), flush=True)
    return 0


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    if argv[:1] == ['capacity-summary']:
        return capacity_main(argv[1:])
    return launch(parse(argv))


if __name__ == '__main__':
    sys.exit(main())
