#!/usr/bin/env python3
"""The advisory attestation input producer (FAC-1007 Phase 1A).

`advisory --out DIR` runs `cargo +1.99.0 deny --locked check advisories` once, from a fresh advisory fetch, and
writes the two inputs of the attestation's advisory group: `advisory_log.txt`, the exact log bytes, and
`advisory_fetch.json`, `{tool, fetched_at, log_sha256, result}` with `result` `clean` (the shape of
scripts/release/evidence.py ADVISORY_KEYS). It writes both files only for a clean run. It never edits or
sanitizes the log: a log that is not UTF-8, is empty, or holds a credential shape or a private path is refused,
and nothing is written. The refusals use the same patterns as scripts/release_producers/evidence.py, copied here.

Run by .github/workflows/release-attestation-inputs.yml, which is read-only. This script reads no token, makes no
request and writes only into DIR. The command runner and the clock are arguments, so tests need no network.

Standard library only. Exit 0 on success, 1 on any refusal.
"""
import argparse
import datetime
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys

TOOLCHAIN = '+1.99.0'
CHECK = ['cargo', TOOLCHAIN, 'deny', '--locked', 'check', 'advisories']
VERSION = ['cargo', TOOLCHAIN, 'deny', '--version']
VERSION_RE = re.compile(r'cargo-deny ([0-9]{1,9}\.[0-9]{1,9}\.[0-9]{1,9})')
LOG_NAME = 'advisory_log.txt'
FETCH_NAME = 'advisory_fetch.json'
# Copied from scripts/release_producers/evidence.py: the attestation is public-capable, so no credential shape and
# no private runner or home path is accepted.
CREDENTIAL_RE = re.compile(r'-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----|\bgh[opsur]_[A-Za-z0-9]{36}'
                           r'|\bgithub_pat_[A-Za-z0-9_]{22,}|\b(?:AKIA|ASIA)[0-9A-Z]{16}\b')
PRIVATE_PATHS = ('/Users/', '/home/', '\\Users\\')


class Refused(Exception):
    """A run that writes nothing. The message is printed after `attestation inputs: `."""


def run_command(argv):
    """(exit code, stdout and stderr together) of one command."""
    done = subprocess.run(argv, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL)
    return done.returncode, done.stdout


def utc_now():
    return datetime.datetime.now(datetime.timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')


def _tool(run):
    code, data = run(VERSION)
    try:
        found = VERSION_RE.fullmatch(data.decode('utf-8').strip()) if code == 0 else None
    except UnicodeDecodeError:
        found = None
    if not found:
        raise Refused('the cargo-deny version could not be read')
    return 'cargo-deny ' + found.group(1) + ' check advisories'


def _checked(log):
    """The log text, or a refusal. Nothing is changed."""
    try:
        text = log.decode('utf-8')
    except UnicodeDecodeError:
        raise Refused('the advisory log is not UTF-8')
    if not text:
        raise Refused('the advisory log is empty')
    if CREDENTIAL_RE.search(text):
        raise Refused('the advisory log holds a credential shape')
    if any(path in text for path in PRIVATE_PATHS):
        raise Refused('the advisory log holds a private path')
    return text


def _put(directory, name, data):
    temporary = directory / (name + '.tmp')
    temporary.write_bytes(data)
    os.replace(temporary, directory / name)


def advisory(out, run=run_command, clock=utc_now):
    """Produce the advisory group into `out`. Returns the exit code."""
    try:
        fetched_at = clock()           # taken before the check runs
        tool = _tool(run)
        code, log = run(CHECK)
        if code != 0:
            raise Refused('the advisory check is not clean')
        _checked(log)
        fetch = {'tool': tool, 'fetched_at': fetched_at, 'log_sha256': hashlib.sha256(log).hexdigest(),
                 'result': 'clean'}
        directory = Path(out)
        directory.mkdir(parents=True, exist_ok=True)
        _put(directory, LOG_NAME, log)
        _put(directory, FETCH_NAME, json.dumps(fetch, sort_keys=True, separators=(',', ':')).encode('utf-8') + b'\n')
    except Refused as err:
        print('attestation inputs: ' + str(err), file=sys.stderr)
        return 1
    except OSError as err:
        print('attestation inputs: ' + (err.strerror or 'a file could not be written'), file=sys.stderr)
        return 1
    print('attestation inputs: the advisory check is clean; wrote ' + LOG_NAME + ' and ' + FETCH_NAME)
    return 0


def main(argv=None, runner=run_command, clock=utc_now):
    parser = argparse.ArgumentParser(prog='attestation_inputs.py', description=__doc__.split('\n')[0])
    commands = parser.add_subparsers(dest='command', required=True)
    sub = commands.add_parser('advisory', help='produce advisory_fetch.json and advisory_log.txt')
    sub.add_argument('--out', required=True, help='the directory to write the two files into')
    args = parser.parse_args(argv)
    return advisory(args.out, runner, clock)


if __name__ == '__main__':
    sys.exit(main())
