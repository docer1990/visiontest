import unittest
import json
import tempfile
from pathlib import Path
from unittest.mock import Mock, patch

from benchmarks import daemon


class DaemonBenchmarkTest(unittest.TestCase):
    def test_summary_uses_median_and_nearest_rank_p95(self):
        self.assertEqual({'median': 2.0, 'p95': 3.0}, daemon.summarize_durations([1, 2, 3]))
        self.assertEqual({'median': 2.5, 'p95': 4.0}, daemon.summarize_durations([4, 1, 3, 2]))
        self.assertEqual(19, daemon.summarize_durations(list(range(1, 21)))['p95'])
        for invalid in [[], [-1], [float('nan')], [float('inf')]]:
            with self.assertRaises(ValueError):
                daemon.summarize_durations(invalid)

    def test_modes_preserve_command_and_failure_evidence(self):
        result = dict(duration_ns=1200000, exit_code=1, stdout='', stderr='outcome is uncertain', timed_out=False)
        with patch.object(daemon, 'run_process', return_value=result) as execute:
            row = daemon.measure(['build/visiontest'], ['get_device_info', '-p', 'ios'],
                                 mode='standalone', phase='subsequent', timeout_ms=10, env={})
        self.assertEqual(['build/visiontest', '--standalone', 'get_device_info', '-p', 'ios'],
                         execute.call_args.args[0])
        self.assertEqual(['get_device_info', '-p', 'ios'], row['command'])
        self.assertEqual(1.2, row['duration_ms'])
        self.assertTrue(row['uncertain'])
        self.assertEqual(1, row['exit_code'])
        self.assertFalse(row['timed_out'])
        self.assertIsNone(row['host_invocation_ns'])
        self.assertIsNone(row['component_init_ns'])
        self.assertIsNone(row['cli_prepare_ns'])

    def test_trace_counts_do_not_hide_admission(self):
        rows = [dict(stage='simctl', durationNs=4), dict(stage='http.exchange', durationNs=5),
                dict(stage='health', durationNs=3), dict(stage='adb', durationNs=2, parentSpanId='op'),
                dict(stage='operation', spanId='op')]
        self.assertEqual({'native_http_count': 1, 'health_count': 1, 'admission_count': 1,
                          'admission_ns': 4, 'adb_count': 1, 'simctl_count': 1}, daemon.trace_counts(rows))

    def test_collection_keeps_identical_parameters_and_records_all_phases(self):
        result = dict(duration_ns=1000000, exit_code=0, stdout='{"running":false}', stderr='', timed_out=False)
        calls = []
        def execute(prefix, command, **kwargs):
            calls.append((command, kwargs['mode']))
            return {**result, 'duration_ms': 1, 'phase': kwargs['phase'], 'mode': kwargs['mode'],
                    'command': command, 'uncertain': False}
        with tempfile.TemporaryDirectory() as temporary, patch.object(daemon, 'run_process', return_value=result):
            output = Path(temporary) / 'result'
            summary = daemon.collect(['build/visiontest'], platform_name='ios', output=output,
                                     repetitions=2, timeout_ms=1000, env={}, target='fixture', execute=execute,
                                     prepare=lambda *a, **kw: {'setup_duration_ns': 9000000000, 'setup_error': None})
            self.assertEqual(18, len(calls))
            self.assertEqual(["get_interactive_elements", "-p", "ios", "--compact", "--json"], calls[12][0])
            self.assertEqual(calls[12][0], calls[15][0])
            self.assertEqual(calls[0][0], calls[3][0])
            self.assertEqual(calls[6][0], calls[9][0])
            self.assertEqual(['flow', '-p', 'ios', '--step',
                              'wait_for_element --resource-id start --timeout 5000 --bundle-id dev.visiontest.benchmark',
                              '--step', 'wait_for_element --resource-id start --timeout 5000 --bundle-id dev.visiontest.benchmark',
                              '--json'], calls[6][0])
            self.assertEqual(2, summary['flow/daemon']['samples'])
            self.assertEqual(1, summary['flow/daemon']['median_ms'])
            self.assertEqual(24, len((output / 'samples.jsonl').read_text().splitlines()))
            calls.clear()
            daemon.collect(['build/visiontest'], platform_name='android', output=Path(temporary) / 'android',
                           repetitions=2, timeout_ms=1000, env={}, target='fixture', execute=execute,
                                     prepare=lambda *a, **kw: {'setup_duration_ns': 9000000000, 'setup_error': None})
            self.assertEqual(['flow', '-p', 'android', '--step',
                              'wait_for_element --resource-id dev.visiontest.benchmark:id/start --timeout 5000',
                              '--step', 'wait_for_element --resource-id dev.visiontest.benchmark:id/start --timeout 5000',
                              '--json'], calls[6][0])
            self.assertEqual(calls[6][0], calls[9][0])

    def test_interrupted_collection_preserves_completed_measurement(self):
        result = dict(exit_code=0, stdout='{}', stderr='', timed_out=False)

        def execute(prefix, command, *, mode, phase, **kwargs):
            if mode == 'daemon' and phase == 'subsequent':
                raise KeyboardInterrupt
            return {**result, 'mode': mode, 'phase': phase}

        with tempfile.TemporaryDirectory() as temporary, patch.object(daemon, 'run_process', return_value=result):
            output = Path(temporary) / 'result'
            with self.assertRaises(KeyboardInterrupt):
                daemon.collect(['build/visiontest'], platform_name='ios', target='fixture',
                               output=output, repetitions=1, timeout_ms=1000, env={}, execute=execute,
                               prepare=lambda *args, **kwargs: {'setup_error': None})
            rows = [json.loads(line) for line in (output / 'samples.jsonl').read_text().splitlines()]
            self.assertEqual(('daemon', 'first_use'), (rows[-1]['mode'], rows[-1]['phase']))
            self.assertEqual('command', rows[-1]['case'])

    def test_default_binary_is_used_for_collection_and_provenance(self):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            argv = ['daemon', '--platform', 'ios', '--target', 'one', '--output', temporary]
            with patch('sys.argv', argv), patch('builtins.print'), \
                    patch.object(Path, 'read_bytes', return_value=b'host'), \
                    patch.object(daemon, 'collect', return_value={}) as collect, \
                    patch.object(daemon, 'run_process', return_value={'stdout': 'test'}) as run:
                daemon.main()
            host = str(Path('build/visiontest').resolve())
            self.assertEqual([host], collect.call_args.args[0])
            run.assert_any_call([host, '--version'], 5000)
            provenance = json.loads((output / 'environment.json').read_text())
            self.assertIn('native_cli_sha256', provenance)
            self.assertEqual(0o600, (output / 'environment.json').stat().st_mode & 0o777)

    def test_complete_trace_exposes_host_costs_and_missing_initialization_is_unmeasured(self):
        result = dict(duration_ns=1200000, exit_code=0, stdout='{}', stderr='', timed_out=False)
        from benchmarks.tests.test_traces import records, span
        rows = records()
        rows[1].update(durationNs=23, metrics={'ipcHandshakeNs': 2, 'queueWaitNs': 3, 'executionNs': 8})
        rows.insert(1, span(1, 'cli.prepare', duration=7, identifier='b' * 32))
        rows[-1]['written'] += 1
        for event in rows[1:-1]:
            event['operation'] = 'get_device_info'
        with tempfile.TemporaryDirectory() as temporary, patch.object(daemon, 'run_process', return_value=result):
            trace = Path(temporary) / 'trace.jsonl'
            trace.write_text('\n'.join(json.dumps(row) for row in rows))
            row = daemon.measure(['build/visiontest'], ['get_device_info'], mode='daemon', phase='subsequent',
                                 timeout_ms=10, env={}, trace_path=trace)
            self.assertTrue(row['trace_complete'])
            self.assertEqual(23, row['host_invocation_ns'])
            self.assertEqual((2, 3, 8), (row['ipc_handshake_ns'], row['queue_wait_ns'], row['execution_ns']))
            self.assertIsNone(row['native_request_ns'])
            self.assertEqual(7, row['cli_prepare_ns'])
            self.assertIsNone(row['component_init_ns'])
            self.assertEqual(0, row['native_http_count'])

    def test_setup_failure_is_retained_and_never_executes_measured_command(self):
        result = dict(duration_ns=1000000, exit_code=0, stdout='{"running":false}', stderr='', timed_out=False)
        with tempfile.TemporaryDirectory() as temporary, patch.object(daemon, 'run_process', return_value=result), \
                patch.object(daemon, 'measure') as execute:
            output = Path(temporary) / 'result'
            summary = daemon.collect(['build/visiontest'], platform_name='ios', target='fixture', output=output,
                                     repetitions=1, timeout_ms=1000, env={}, execute=execute,
                                     prepare=lambda *a, **kw: {'setup_duration_ns': 9, 'setup_error': 'fixture not ready'})
            execute.assert_not_called()
            self.assertEqual(2, summary['first_use/flow/daemon']['setup_failures'])
            self.assertNotIn('flow/daemon', summary)
            rows = [json.loads(line) for line in (output / 'samples.jsonl').read_text().splitlines()]
            failures = [r for r in rows if r.get('setup_error')]
            self.assertEqual(12, len(failures))
            self.assertTrue(all(r['phase'] == 'first_use' for r in failures))
            self.assertTrue(all(r['duration_ns'] is None and r['exit_code'] is None for r in failures))

    def test_fixture_preparation_resets_only_fixed_namespace_and_uses_standalone_readiness(self):
        self.assertTrue(callable(getattr(daemon, 'prepare_fixture', None)), 'fixture reset/readiness seam is required')
        success = dict(exit_code=0, stdout='', stderr='', timed_out=False, duration_ns=1)
        inventory = {**success, 'stdout': 'List of devices attached\nfixture device\n'}
        installed = {**success, 'stdout': 'package:/fixture.apk'}
        with patch.object(daemon, 'run_process', side_effect=[inventory, installed, success, success]) as run, \
                patch.object(daemon, 'wait_fixture_ready', return_value=(True, None)) as ready:
            result = daemon.prepare_fixture(['build/visiontest'], platform_name='android', target='fixture', timeout_ms=1000, env={})
            self.assertIsNone(result['setup_error'])
            self.assertEqual(['adb', '-s', 'fixture', 'shell', 'am', 'force-stop', 'dev.visiontest.benchmark'],
                             run.call_args_list[2].args[0])
            self.assertEqual(['build/visiontest', '--standalone'], ready.call_args.args[1]['cliPrefix'])

    def test_ambiguous_target_never_resets_an_app(self):
        inventory = dict(exit_code=0, stdout='List of devices attached\nfixture device\nother device\n',
                         stderr='', timed_out=False, duration_ns=1)
        with patch.object(daemon, 'run_process', return_value=inventory) as run:
            result = daemon.prepare_fixture(['build/visiontest'], platform_name='android', target='fixture', timeout_ms=1000, env={})
        self.assertIsNotNone(result['setup_error'])
        self.assertEqual(1, run.call_count)

    def test_ios_preparation_accepts_absent_fixture_process_but_never_resets_other_bundle(self):
        success = dict(exit_code=0, stdout='', stderr='', timed_out=False, duration_ns=1)
        inventory = {**success, 'stdout': '{"devices":{"runtime":[{"udid":"fixture","state":"Booted"}]}}'}
        installed = {**success, 'stdout': '/synthetic/BenchmarkFixture.app'}
        absent = {**success, 'exit_code': 3}
        with patch.object(daemon, 'run_process', side_effect=[inventory, installed, absent, success]) as run, \
                patch.object(daemon, 'wait_fixture_ready', return_value=(True, None)):
            result = daemon.prepare_fixture(['build/visiontest'], platform_name='ios', target='fixture', timeout_ms=1000, env={})
        self.assertIsNone(result['setup_error'])
        self.assertEqual(['xcrun', 'simctl', 'terminate', 'fixture', 'dev.visiontest.benchmark'], run.call_args_list[2].args[0])
        self.assertEqual(['xcrun', 'simctl', 'launch', 'fixture', 'dev.visiontest.benchmark', 'navigation', 'en'],
                         run.call_args_list[3].args[0])

    def test_normally_returned_operation_failure_is_never_a_successful_duration(self):
        result = dict(duration_ns=1200000, exit_code=0, stdout='{"success":false,"error":"native failure"}',
                      stderr='', timed_out=False)
        with patch.object(daemon, 'run_process', return_value=result):
            row = daemon.measure(['build/visiontest'], ['get_device_info'], mode='daemon', phase='subsequent',
                                 timeout_ms=10, env={})
        self.assertTrue(row['operation_failed'])

    def test_partial_trace_and_unknown_certainty_keep_failed_attempt(self):
        result = dict(duration_ns=100, exit_code=0, timed_out=False, stderr='',
                      stdout='{"steps":[{"certainty":"unknown"}]}')
        with tempfile.TemporaryDirectory() as tmp, patch.object(daemon, 'run_process', return_value=result):
            path = Path(tmp) / 'trace'
            path.write_text('{"type":')
            row = daemon.measure(['host'], ['flow'], mode='daemon', phase='first_use',
                                 env={}, timeout_ms=10, trace_path=path)
            self.assertFalse(row['trace_complete'])
            self.assertTrue(row['uncertain'])
            self.assertEqual(1, daemon.summarize([row])['failures'])

    def test_mcp_wait_and_returned_timeout(self):
        session = Mock()
        session.call_tool.return_value = {'isError': False, 'content': [
            {'type': 'text', 'text': 'Operation timed out [Code: ERR_TIMEOUT]'}]}
        row = daemon.measure_mcp(session, 'ios', 'wait', 'workflow')
        session.call_tool.assert_called_once_with('ios_wait_for_element',
            {'resourceId': 'start', 'timeoutMs': 5000, 'bundleId': 'dev.visiontest.benchmark'})
        self.assertTrue(row['timed_out'])
        self.assertTrue(row['operation_failed'])

    def test_overlapping_throughput_uses_common_wall_window(self):
        rows = [dict(phase="overlap", exit_code=0, duration_ms=1000, timed_out=False, uncertain=False,
                     start_ns=start, end_ns=start + 10**9) for start in [0, 500000000]]
        self.assertAlmostEqual(2 / 1.5, daemon.summarize(rows)['successes_per_second'])

    def test_load_setup_failure_never_dispatches(self):
        session, record = Mock(), Mock()
        daemon.load([], {}, session, 'ios', {}, Path('.'), 10, 1, {}, record,
                    lambda: {'setup_error': 'ambiguous target'})
        session.call_tool.assert_not_called()
        self.assertEqual('ambiguous target', record.call_args.args[0]['setup_error'])

    def test_native_service_requires_metadata_for_every_exchange(self):
        root = dict(invocationId='i', stage='invocation', durationNs=40, outcome='returned')
        rows = [root, dict(invocationId='i', stage='http.exchange', durationNs=15),
                dict(invocationId='i', type='native.timing', status='available',
                     clockDomain='native.request', requestSpanId='a',
                     spans=[dict(stage='request', durationNs=10)])]
        self.assertEqual(10, daemon.describe(rows, root)['native_request_ns'])
        rows.append(rows[1])
        self.assertIsNone(daemon.describe(rows, root)['native_request_ns'])

    def test_single_workflows_then_two_cli_clients_and_one_mcp_share_load_window(self):
        session = Mock()
        session.call_tool.return_value = {'structuredContent': {
            'success': True, 'format': 'compact-v1', 'elements': [{'selector': {'resourceId': 'start'}}],
            'found': True, 'resourceId': 'start', 'displayWidth': 400, 'displayHeight': 800,
            'productName': 'simulator', 'osVersion': '26.5'}}
        def cli(prefix, command, **kwargs):
            return dict(mode='daemon', phase=kwargs['phase'], command=command,
                        duration_ms=1, exit_code=0, start_ns=1, end_ns=1000001)
        rows = []
        commands = {key: [key] for key in ('command', 'compact', 'flow')}
        with patch.object(daemon, 'monitor'), patch.object(daemon, 'measure', cli):
            daemon.load([], commands, session, 'ios', {}, Path('.'), 10, 0, {}, rows.append,
                        lambda: {'setup_error': None})
        report = daemon.report(rows)
        self.assertEqual(12, report['workflow/daemon']['samples'])
        self.assertEqual(12, report['workflow/mcp']['samples'])
        self.assertEqual(3, report['overlap/all']['samples'])
        self.assertEqual(2, report['overlap/daemon']['samples'])
        self.assertEqual(1, report['overlap/mcp']['samples'])
        self.assertEqual(report['overlap/all']['elapsed_s'], report['overlap/daemon']['elapsed_s'])
        self.assertEqual(13, session.call_tool.call_count)
        self.assertEqual(0, report['workflow/mcp']['failures'])

    def test_invalid_metric_is_a_gap_not_a_latency(self):
        from benchmarks.tests.test_traces import records
        rows = records()
        rows[1]['metrics'] = {'queueWaitNs': -1}
        sample = dict(command=['info'])
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'trace'
            path.write_text('\n'.join(map(json.dumps, rows)))
            daemon.attach_trace(path, [sample])
        self.assertFalse(sample['trace_complete'])
        self.assertIsNone(sample['queue_wait_ns'])

    def test_failed_mcp_initialization_is_not_dropped(self):
        from benchmarks.mcp import McpTimeoutError
        rows = []
        with patch.object(daemon, 'McpSession') as session:
            session.return_value.__enter__.return_value.initialize.side_effect = McpTimeoutError('timeout')
            daemon.run_session([], {}, 'android', 'one', {}, Path('.'), 1, 1, 1, None,
                               rows.append, None)
        report = daemon.report(rows)['session_error/session/mcp']
        self.assertEqual(1, report['failures'])
        self.assertEqual(1, report['timeouts'])

    def test_mcp_skipped_setup_does_not_consume_first_use(self):
        rows = []
        prepare = Mock(side_effect=[{'setup_error': 'offline'}, {'setup_error': None}])
        with tempfile.TemporaryDirectory() as tmp, patch.object(daemon, 'McpSession') as session, \
                patch.object(daemon, 'load'), patch.object(daemon, 'rss_kib'):
            client = session.return_value.__enter__.return_value
            client.timings = {}
            client.call_tool.return_value = {'structuredContent': {'found': True, 'resourceId': 'start'}}
            daemon.run_session([], {}, 'ios', 'one', {}, Path(tmp), 1, 1, 1, None, rows.append, prepare)
        self.assertEqual(['first_use'] * 3 + ['subsequent'], [r['phase'] for r in rows if 'response' in r])

    def test_dead_mcp_session_preserves_timeout_and_stops_before_load(self):
        from benchmarks.mcp import McpTimeoutError
        rows = []
        with tempfile.TemporaryDirectory() as tmp, patch.object(daemon, 'McpSession') as session, \
                patch.object(daemon, 'load') as load, patch.object(daemon, 'rss_kib'):
            client = session.return_value.__enter__.return_value
            client.timings = {}
            client.call_tool.side_effect = McpTimeoutError('timed out waiting for MCP response')
            daemon.run_session([], {}, 'ios', 'one', {}, Path(tmp), 1, 1, 1, None, rows.append,
                               lambda *a, **kw: {'setup_error': None})
            load.assert_not_called()
            self.assertEqual(1, client.call_tool.call_count)
        self.assertTrue(rows[1]['uncertain'])
        self.assertTrue(rows[1]['timed_out'])
        self.assertEqual('session_error', rows[-1]['phase'])

    def test_compact_requires_fixture_control_in_both_modes(self):
        session = Mock()
        payload = {'success': True, 'format': 'compact-v1', 'elements': []}
        for expected in [True, False]:
            session.call_tool.return_value = {'structuredContent': payload}
            result = dict(exit_code=0, duration_ns=1, timed_out=False, stdout=json.dumps(payload), stderr='')
            with patch.object(daemon, 'run_process', return_value=result):
                cli = daemon.measure(['host'], ['get_interactive_elements', '-p', 'ios', '--compact', '--json'],
                                     mode='daemon', phase='workflow', timeout_ms=1000, env={})
            mcp = daemon.measure_mcp(session, 'ios', 'compact', 'workflow')
            self.assertEqual(expected, cli['operation_failed'])
            self.assertEqual(expected, mcp['operation_failed'])
            payload['elements'].append({'selector': {'resourceId': 'start'}})

    def test_collection_creates_private_files_even_with_permissive_umask(self):
        import subprocess
        import sys
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / 'run'
            subprocess.run([sys.executable, '-B', '-c', """
from pathlib import Path
import sys
from unittest.mock import patch
from benchmarks import daemon

out = Path(sys.argv[1])
def prepare(*args, **kwargs):
    assert out.stat().st_mode & 0o777 == 0o700
    assert (out / 'samples.jsonl').stat().st_mode & 0o777 == 0o600
    return {'setup_error': 'offline'}

result = dict(stdout='{}', stderr='', exit_code=0, timed_out=False, duration_ns=1)
with patch.object(daemon, 'run_process', return_value=result), patch.object(daemon.time, 'sleep'):
    daemon.collect(['host'], platform_name='ios', target='fixture', output=out,
                   repetitions=1, timeout_ms=100, env={}, prepare=prepare)
with daemon.monitor(out / 'resources.jsonl', {}, 1, 0):
    pass
""", str(output)], check=True, umask=0o022)
            for name in ('samples.jsonl', 'summary.json', 'resources.jsonl'):
                self.assertEqual(0o600, (output / name).stat().st_mode & 0o777)

    def test_ctrl_c_during_overlap_journals_submitted_requests_once(self):
        import signal
        from concurrent.futures import Future
        from threading import Event

        original = Future.result
        commands = {key: [key] for key in ('command', 'compact', 'flow')}
        for interrupt_at in (1, 2):
            with self.subTest(wait=interrupt_at):
                rows = []
                release = Event()
                waits = 0

                def interrupt_wait(future, *args, **kwargs):
                    nonlocal waits
                    waits += 1
                    if waits == interrupt_at:
                        try:
                            signal.raise_signal(signal.SIGINT)
                        finally:
                            release.set()
                    return original(future, *args, **kwargs)

                def cli(prefix, command, **kwargs):
                    if kwargs['phase'] == 'overlap' and interrupt_at == 1:
                        self.assertTrue(release.wait(5))
                    return dict(mode='daemon', phase=kwargs['phase'], exit_code=0)

                def mcp(session, platform, name, phase):
                    if phase == 'overlap':
                        self.assertTrue(release.wait(5))
                    return dict(mode='mcp', phase=phase, timed_out=True, uncertain=True)

                with patch.object(daemon, 'monitor'), patch.object(Future, 'result', interrupt_wait), \
                        patch.object(daemon, 'measure', side_effect=cli) as run_cli, \
                        patch.object(daemon, 'measure_mcp', side_effect=mcp) as run_mcp:
                    with self.assertRaises(KeyboardInterrupt):
                        daemon.load([], commands, None, 'ios', {}, Path('.'), 10, 0, {}, rows.append,
                                    lambda: {'setup_error': None})
                overlap = [row for row in rows if row['phase'] == 'overlap']
                self.assertCountEqual(['cli1', 'cli2', 'mcp'], [row['lane'] for row in overlap])
                self.assertTrue(next(row for row in overlap if row['lane'] == 'mcp')['uncertain'])
                self.assertEqual((14, 13), (run_cli.call_count, run_mcp.call_count))
