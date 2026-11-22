#!/usr/bin/env python3
"""Repeat exact local tests alone and with six bounded CPU loops (no builds).

Build the test executables first. --case BINARY=TEST selects an exact test;
--suite BINARY selects every test reported by that executable's --list.
All generated files and CPU processes belong to --scratch.
"""
import argparse
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--case', action='append', default=[])
    parser.add_argument('--suite', action='append', default=[])
    parser.add_argument('--command-case', action='append', default=[], help='NAME=JSON argv for a non-Rust exact test')
    parser.add_argument('--scratch', type=Path, required=True)
    parser.add_argument('--resume-from', type=Path)
    parser.add_argument('--repeat', type=int, default=20)
    parser.add_argument('--workers', type=int, default=6)
    parser.add_argument('--test-seconds', type=int, default=240)
    parser.add_argument('--total-seconds', type=int, default=18000)
    args = parser.parse_args()
    if not (1 <= args.repeat <= 100 and 1 <= args.workers <= 6):
        parser.error('repeat must be 1..100 and workers 1..6')
    args.scratch.mkdir(parents=True, exist_ok=True)
    scratch = args.scratch.resolve()
    cases = [tuple(case.split('=', 1)) for case in args.case]
    command_cases = {}
    for case in args.command_case:
        name, encoded = case.split('=', 1)
        command = json.loads(encoded)
        if not isinstance(command, list) or not command or not all(isinstance(arg, str) for arg in command):
            parser.error('command-case requires a nonempty array of strings')
        command_cases[name] = command
        cases.append(('', name))
    for binary in args.suite:
        listed = subprocess.run([binary, '--list', '--format', 'terse'],
                                capture_output=True, text=True, check=True, timeout=30)
        cases.extend((binary, line[:-6]) for line in listed.stdout.splitlines()
                     if line.endswith(': test'))
    if not cases:
        parser.error('at least one case or suite is required')
    cpu_script = scratch / 'cpu-load.py'
    cpu_script.write_text('''import os,sys,time
os.chdir(sys.argv[1]); os.nice(10)
end=float(sys.argv[2]); x=1
while time.monotonic()<end:
 for _ in range(20000): x=(x*0x19660d+0x3c6ef35f)&0xffffffff
''')
    deadline = time.monotonic() + args.total_seconds
    results = []
    if args.resume_from:
        results = [json.loads(line) for line in args.resume_from.read_text().splitlines() if json.loads(line)['code'] == 0]
    done = {(r['phase'], r['name'], r['iteration']) for r in results}
    with (scratch / 'results.jsonl').open('w') as records:
        for row in results:
            records.write(json.dumps(row) + '\n')
        records.flush()
        for phase in ['alone', 'load']:
            workers = []
            try:
                if phase == 'load':
                    workers = [subprocess.Popen([sys.executable, str(cpu_script),
                               str(scratch), str(deadline)], cwd=scratch)
                               for _ in range(args.workers)]
                for binary, name in cases:
                    for iteration in range(1, args.repeat + 1):
                        if (phase, name, iteration) in done:
                            continue
                        remaining = deadline - time.monotonic()
                        if remaining <= 0:
                            raise TimeoutError('overall verification safety limit reached')
                        if phase == 'load' and any(w.poll() is not None for w in workers):
                            raise RuntimeError('a CPU loop ended before the loaded test')
                        log = scratch / f'{len(results):05d}-{phase}-{name.split("::")[-1]}.log'
                        started = time.monotonic()
                        with log.open('w') as output:
                            command = command_cases.get(name, [binary, '--exact', name, '--nocapture', '--test-threads=1'])
                            child = subprocess.Popen(['nice', '-n', '10', *command],
                                env=dict(os.environ, TMPDIR=str(scratch)),
                                stdout=output, stderr=subprocess.STDOUT,
                                start_new_session=True)
                            try:
                                code = child.wait(timeout=min(args.test_seconds, remaining))
                            except BaseException:
                                os.killpg(child.pid, signal.SIGKILL)
                                child.wait()
                                raise
                        if code == 0 and name not in command_cases and 'test result: ok. 1 passed' not in log.read_text(errors="replace"):
                            code = 1
                        row = dict(phase=phase, name=name, iteration=iteration, code=code,
                                   seconds=round(time.monotonic()-started, 3))
                        results.append(row)
                        records.write(json.dumps(row) + '\n'); records.flush()
                        print(json.dumps(row), flush=True)
                        if code:
                            print(log.read_text(), file=sys.stderr)
                            return 1
            finally:
                for worker in workers:
                    if worker.poll() is None:
                        worker.terminate()
                for worker in workers:
                    try:
                        worker.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        worker.kill(); worker.wait()
    print(json.dumps(dict(cases=len(cases), repeat=args.repeat,
                          passed=len(results), workers=args.workers)), flush=True)
    return 0


if __name__ == '__main__':
    sys.exit(main())
