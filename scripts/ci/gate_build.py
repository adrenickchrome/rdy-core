#!/usr/bin/env python3
"""Launches the gate (`cargo qa ...`) in a new, empty target directory of its own.

usage: gate_build.py --target-dir <new dir> [--receipt <file>] cargo qa <gate arguments...>

Every gate launch, the first run and each retry, builds from nothing: no compiled output survives from
an earlier run. Cargo trusts a file's mtime, so an old executable beside a same-length source change with
an old mtime would pass for the new source. This script never reuses outputs, and so never has to decide
whether they are current.

Before Cargo or the gate runs, the script:
  - refuses a target directory that already exists, empty or not, or that is a link or a reparse point;
  - creates the directory itself (an exclusive create), and checks that it is a plain, empty directory;
  - refuses a variable that moves the build's outputs, wraps the compiler, picks another target triple
    or overrides the gate profile, and clears the compiler wrappers that a Cargo config could name;
  - refuses a command other than `cargo qa`: no other Cargo command, toolchain or Cargo option;
  - refuses a checkout with a changed tracked file, so its commit names the source;
  - refuses a receipt path inside the target directory: the reports stay outside the compiled outputs.
Then it asks Cargo for its effective target directory (`cargo metadata`, which builds nothing) and
refuses any other one. The gate, its CLI, the discovery build, the env probe and the fresh check all
inherit CARGO_TARGET_DIR from here.

Each launch and each refusal appends a record to the receipt (default target/qa/gate-launch.json): the
checkout commit and tree, the lockfile hash, the toolchain, the profile, features and flags, the host and
target, the target directory and the command. The receipt is a diagnostic. It never allows a reuse.

Exit status: the gate's own status, or 2 for a refusal (the gate's status for a usage error).
"""
import argparse
import datetime
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys

REFUSED = 2

# Variables that would put the outputs elsewhere, run a compiler wrapper or cache, or build for another
# triple than the host.
REFUSED_VARS = ('CARGO_BUILD_TARGET_DIR', 'CARGO_BUILD_TARGET', 'RUSTC_WRAPPER', 'RUSTC_WORKSPACE_WRAPPER',
                'CARGO_BUILD_RUSTC_WRAPPER', 'CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER')
# The gate profile inherits the release profile: an override of either changes the gate's build.
REFUSED_PREFIXES = ('CARGO_PROFILE_GATE_', 'CARGO_PROFILE_RELEASE_')
# The flags the receipt records.
FLAG_VARS = ('RUSTFLAGS', 'CARGO_ENCODED_RUSTFLAGS', 'CARGO_BUILD_RUSTFLAGS', 'RUSTDOCFLAGS', 'CARGO_INCREMENTAL',
             'CARGO_NET_OFFLINE', 'RUSTUP_TOOLCHAIN', 'CARGO_PROFILE_DEV_DEBUG', 'CARGO_PROFILE_TEST_DEBUG')


class Refusal(Exception):
    pass


def parse(argv):
    parser = argparse.ArgumentParser(prog='gate_build.py', description='Launch the gate in a new empty target.')
    parser.add_argument('--target-dir', required=True, help='the new target directory; it must not exist')
    parser.add_argument('--receipt', default=os.path.join('target', 'qa', 'gate-launch.json'),
                        help='the launch receipt, appended to (default target/qa/gate-launch.json)')
    parser.add_argument('command', nargs=argparse.REMAINDER, help='cargo qa <gate arguments...>')
    args = parser.parse_args(argv)
    if args.command[:1] == ['--']:
        args.command = args.command[1:]
    return args


def env_refusals(env):
    """The variables of `env` that would move, wrap or re-profile the build, sorted."""
    found = [name for name in REFUSED_VARS if env.get(name)]
    found += [name for name in env if name.startswith(REFUSED_PREFIXES) and env[name]]
    return sorted(set(found))


def check_command(command):
    if command[:2] != ['cargo', 'qa']:
        raise Refusal('only `cargo qa <gate arguments>` launches here, not `%s`' % ' '.join(command))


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


def host_of(rustc_vv):
    match = re.search(r'^host: (\S+)$', rustc_vv, re.M)
    return match.group(1) if match else None


def qa_alias(cwd):
    """The `qa` alias of the checkout's .cargo/config.toml, as written."""
    path = os.path.join(cwd, '.cargo', 'config.toml')
    try:
        text = open(path, encoding='utf-8').read()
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


def launch(args, env=None, cwd=None):
    env = dict(os.environ if env is None else env)
    cwd = os.getcwd() if cwd is None else cwd
    receipt = os.path.abspath(os.path.join(cwd, args.receipt))
    record = {'started_at': datetime.datetime.now(datetime.timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ'),
              'cwd': cwd, 'command': list(args.command), 'requested_target_dir': args.target_dir,
              'inherited_target_dir': env.get('CARGO_TARGET_DIR'), 'refusal': None, 'status': None}
    try:
        target = target_path(os.path.join(cwd, args.target_dir))
        record['target_dir'] = target
        refuse_existing(target)
        check_command(list(args.command))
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
        claim(target)
        # Cargo reads CARGO_TARGET_DIR before any config's build.target-dir, and an empty wrapper
        # variable switches off a wrapper that a config names.
        env['CARGO_TARGET_DIR'] = target
        env['RUSTC_WRAPPER'] = ''
        env['RUSTC_WORKSPACE_WRAPPER'] = ''
        sha, tree, dirty, untracked = checkout(cwd, env)
        record.update(checkout_sha=sha, source_tree=tree, dirty=dirty, untracked=len(untracked))
        if dirty:
            raise Refusal('the checkout has changed tracked files, so commit %s does not name the source: %s'
                          % (sha, ', '.join(dirty[:20])))
        rustc_vv = output([rustc, '-vV'], cwd, env)
        alias = qa_alias(cwd)
        host = host_of(rustc_vv)
        record.update(toolchain={'rustc': rustc_vv.strip(), 'cargo': output([cargo, '-V'], cwd, env).strip()},
                      host=host, target=host, qa_alias=alias,
                      profile=(alias_option(alias, '--profile') or [None])[-1],
                      features=alias_option(alias, '--features'),
                      flags={name: env[name] for name in FLAG_VARS if name in env},
                      lockfile_sha256=sha256_of(os.path.join(cwd, 'Cargo.lock')))
        metadata = output([cargo, 'metadata', '--format-version', '1', '--no-deps', '--offline'], cwd, env)
        try:
            effective = json.loads(metadata)['target_directory']
        except (ValueError, KeyError, TypeError):
            raise Refusal('`cargo metadata` gave no target directory')
        record['effective_target_dir'] = effective
        if not same_dir(effective, target):
            raise Refusal('Cargo\'s effective target directory is %s, not the new %s' % (effective, target))
        if os.listdir(target):
            raise Refusal('the target directory %s is not empty before the launch' % target)
    except Refusal as e:
        record['refusal'] = str(e)
        write_receipt(receipt, record)
        print('gate_build: refused: %s' % e, file=sys.stderr)
        return REFUSED
    index = write_receipt(receipt, record)
    print('gate_build: %s in the new empty target %s, at %s' % (' '.join(args.command), target, sha), flush=True)
    status = subprocess.call([cargo] + list(args.command[1:]), cwd=cwd, env=env)
    if status < 0:
        status = 128 - status
    record['status'] = status
    write_receipt(receipt, record, index)
    return status


def main(argv=None):
    return launch(parse(sys.argv[1:] if argv is None else argv))


if __name__ == '__main__':
    sys.exit(main())
