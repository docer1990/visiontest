"""Sample persistent host processes around the benchmark load."""
import json
import math
import os
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
from threading import Event

from benchmarks.execution import run_process


def private_output(path):
    def create(name, flags):
        return os.open(name, flags, 0o600)
    return open(path, 'x', encoding='utf-8', opener=create)


def _output(*args):
    result = run_process(list(args), 2000, {'LC_ALL': 'C'})
    if result['exit_code'] or result['timed_out']:
        return ''
    return result['stdout']


def _descriptors(pid):
    if sys.platform.startswith('linux'):
        try:
            files = list(Path(f'/proc/{pid}/fd').iterdir())
            return len(files), sum(str(file.readlink()).startswith('socket:') for file in files)
        except OSError:
            pass

    fields = _output('lsof', '-nP', '-a', '-p', pid, '-Fft').splitlines()
    if not fields or fields[0] != 'p' + pid:
        return None, None
    fds = typed = sockets = 0
    numeric = False
    for field in fields:
        if field.startswith('f'):
            numeric = field[1:].isdigit()
            fds += numeric
        elif numeric and field.startswith('t') and len(field) > 1:
            typed += 1
            sockets += field in {'tIPv4', 'tIPv6', 'tunix', 'tSOCK', 'tsock'}
    return fds, sockets if typed == fds else None


def counters(pid: int) -> dict:
    process = str(pid)
    values = _output('ps', '-p', process, '-o', '%cpu=,rss=').split()
    cpu = rss = None
    if len(values) == 2:
        try:
            percent = float(values[0])
            if math.isfinite(percent) and percent >= 0:
                cpu = percent
        except ValueError:
            pass
        if values[1].isdigit():
            rss = int(values[1])
    flag = '-M' if sys.platform == 'darwin' else '-L'
    threads = _output('ps', flag, '-p', process).splitlines()[1:]
    fds, sockets = _descriptors(process)
    return dict(cpu=cpu, rss_kib=rss, threads=len(threads) or None, fds=fds, sockets=sockets)


@contextmanager
def monitor(path: Path, pids: dict[str, int], interval: float, idle: float):
    """Emit Unix timestamps in seconds and CPU percentages reported by ps."""
    if not math.isfinite(interval) or interval <= 0 or not math.isfinite(idle) or idle < 0:
        raise ValueError('interval must be positive and idle nonnegative, both finite')
    stop = Event()
    with private_output(path) as stream:
        def sample(phase):
            for mode, pid in pids.items():
                row = dict(phase=phase, mode=mode, pid=pid, time=time.time(), **counters(pid))
                print(json.dumps(row), file=stream, flush=True)

        def idle_samples(phase):
            end = time.monotonic() + idle
            sample(phase)
            while time.monotonic() < end:
                time.sleep(max(0, min(interval, end - time.monotonic())))
                sample(phase)

        def load_samples():
            while True:
                started = time.monotonic()
                sample('load')
                if stop.wait(interval - (time.monotonic() - started)):
                    return

        idle_samples('before')
        with ThreadPoolExecutor(max_workers=1) as pool:
            worker = pool.submit(load_samples)
            try:
                yield
            finally:
                stop.set()
                worker.result()
                idle_samples('after')
