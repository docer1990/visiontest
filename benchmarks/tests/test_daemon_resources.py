import json
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

from benchmarks import daemon_resources as resources


class DaemonResourcesTest(unittest.TestCase):
    def test_macos_counts_threads_and_only_numeric_descriptors(self):
        def execute(argv, timeout_ms, env):
            output = {
                ('ps', '-p', '123', '-o', '%cpu=,rss='): ' 12.5  3000\n',
                ('ps', '-M', '-p', '123'): 'USER PID TT\nme 123 ??\n   123 ??\n',
                ('lsof', '-nP', '-a', '-p', '123', '-Fft'):
                    'p123\nfcwd\ntDIR\nftxt\ntREG\nf0\ntCHR\nf1\ntIPv4\nf4\ntunix\nf10\ntIPv6\n',
            }[tuple(argv)]
            return dict(exit_code=0, timed_out=False, stdout=output)

        with patch('sys.platform', 'darwin'), patch.object(resources, 'run_process', execute):
            self.assertEqual(dict(cpu=12.5, rss_kib=3000, threads=2, fds=4, sockets=3),
                             resources.counters(123))

    def test_partial_or_failed_tools_leave_missing_counters_null(self):
        with patch('sys.platform', 'darwin'), patch.object(resources, 'run_process', side_effect=[
            dict(exit_code=0, timed_out=False, stdout='- 1456\n'),
            dict(exit_code=0, timed_out=False, stdout='USER PID TT\n'),
            dict(exit_code=1, timed_out=False, stdout='p123\nf1\ntREG\n'),
        ]):
            self.assertEqual(dict(cpu=None, rss_kib=1456, threads=None, fds=None, sockets=None),
                             resources.counters(123))

    def test_sampler_flushes_both_processes_and_records_idle_after_interruption(self):
        pids = {'daemon': 123, 'mcp': 124}
        unavailable = dict(exit_code=127, timed_out=False, stdout='')
        with tempfile.TemporaryDirectory() as directory, patch('sys.platform', 'darwin'), \
                patch.object(resources, 'run_process', return_value=unavailable):
            path = Path(directory) / 'resources.jsonl'
            with self.assertRaises(KeyboardInterrupt):
                with resources.monitor(path, pids, interval=.01, idle=.02):
                    deadline = time.monotonic() + 2
                    while path.read_text().count('"load"') < 4:
                        self.assertLess(time.monotonic(), deadline)
                        time.sleep(.005)
                    raise KeyboardInterrupt
            rows = [json.loads(line) for line in path.read_text().splitlines()]
        for mode, pid in pids.items():
            samples = [row for row in rows if row['mode'] == mode]
            phases = [row['phase'] for row in samples]
            self.assertEqual(['before', 'load', 'after'], list(dict.fromkeys(phases)))
            for phase in ('before', 'load', 'after'):
                self.assertGreaterEqual(phases.count(phase), 2)
            for row in samples:
                self.assertEqual(pid, row['pid'])
                self.assertGreater(row['time'], 0)
                for key in ('cpu', 'rss_kib', 'threads', 'fds', 'sockets'):
                    self.assertIsNone(row[key])

    def test_incomplete_file_types_do_not_imply_zero_sockets(self):
        for fields, expected in [('f1\ntREG\n', 0), ('f1\n', None)]:
            result = dict(exit_code=0, timed_out=False, stdout='p123\n' + fields)
            with patch('sys.platform', 'darwin'), patch.object(resources, 'run_process', return_value=result):
                self.assertEqual((1, expected), resources._descriptors('123'))
