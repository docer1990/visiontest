"""Measure paired Rust CLI and MCP workloads against a prepared native fixture."""
import argparse
import hashlib
import json
import math
import os
import platform
import statistics
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Lock

from benchmarks.assertions import evaluate
from benchmarks.daemon_resources import monitor, private_output
from benchmarks.mcp import McpSession, McpProtocolError, McpTimeoutError, _public_payload
from benchmarks.traces import join_trace
from benchmarks.execution import run_process
from benchmarks.fixtures import validate_target, wait_fixture_ready


def summarize_durations(values: list[float]) -> dict[str, float]:
    if not values or any(not math.isfinite(v) or v < 0 for v in values):
        raise ValueError('durations must be nonempty, finite and nonnegative')
    ordered = sorted(values)
    return {'median': float(statistics.median(ordered)),
            'p95': float(ordered[math.ceil(len(ordered) * .95) - 1])}


def trace_counts(rows):
    by_id = {r['spanId']: r for r in rows if 'spanId' in r}
    def outside_operation(row):
        seen = set()
        while row.get('parentSpanId') in by_id:
            parent = row['parentSpanId']
            if parent in seen:
                return False
            seen.add(parent)
            row = by_id[parent]
            if row.get('stage') == 'operation':
                return False
        return True
    admission = [r for r in rows if r.get('stage') in {'adb', 'simctl'} and outside_operation(r)]
    return {'native_http_count': sum(r.get('stage') == 'http.exchange' for r in rows),
            'health_count': sum(r.get('stage') == 'health' for r in rows),
            'admission_count': len(admission),
            'admission_ns': sum(r.get('durationNs', 0) for r in admission),
            'adb_count': sum(r.get('stage') == 'adb' for r in rows),
            'simctl_count': sum(r.get('stage') == 'simctl' for r in rows)}


def describe(rows, root):
    own = [r for r in rows if r.get('invocationId') == root['invocationId']]

    def total(stage):
        values = [r['durationNs'] for r in own if r.get('stage') == stage]
        return sum(values) if values else None

    metrics = root.get('metrics', {})
    if not isinstance(metrics, dict) or any(type(v) is not int or not 0 <= v < 2**63
                                            for v in metrics.values()):
        raise ValueError('invalid invocation metrics')
    counts = trace_counts(own)
    native = [r for r in own if r.get('type') == 'native.timing']

    def native_total(stage):
        if not native or len(native) != counts['native_http_count']:
            return None
        if len({r['requestSpanId'] for r in native}) != len(native):
            return None
        duration = 0
        for snapshot in native:
            if snapshot.get('status') != 'available' or snapshot.get('clockDomain') != 'native.request':
                return None
            spans = [s for s in snapshot['spans'] if s['stage'] == stage]
            if len(spans) != 1 or (stage == 'request' and spans[0].get('parentSpanId') is not None):
                return None
            duration += spans[0]['durationNs']
        return duration

    return {**counts, 'host_invocation_ns': root['durationNs'],
            'component_init_ns': total('component.init'), 'cli_prepare_ns': total('cli.prepare'),
            'device_discovery_ns': total('device.discovery'), 'health_ns': total('health'),
            'http_exchange_ns': total('http.exchange'), 'operation_ns': total('operation'),
            'ipc_handshake_ns': metrics.get('ipcHandshakeNs'), 'queue_wait_ns': metrics.get('queueWaitNs'),
            'execution_ns': metrics.get('executionNs'), 'native_request_ns': native_total('request'),
            'native_operation_ns': native_total('operation'), 'native_queue_ns': native_total('queue_wait'),
            'trace_outcome': root['outcome']}


def attach_trace(path, samples):
    calls = [dict(sample_id=i, operation=row['command'][0], measured=True)
             for i, row in enumerate(samples)]
    joined = join_trace(path, calls, describe=describe) if path else {}
    for i, row in enumerate(samples):
        row.update(joined.get(i, {'trace_complete': False}))
        if not row['trace_complete']:
            row.update(dict.fromkeys([*trace_counts([]), *TIMINGS]))
        if row.get('trace_outcome') == 'timeout':
            row['timed_out'] = True


TIMINGS = ('host_invocation_ns', 'component_init_ns', 'cli_prepare_ns', 'device_discovery_ns',
           'admission_ns', 'health_ns', 'http_exchange_ns', 'operation_ns', 'ipc_handshake_ns',
           'queue_wait_ns', 'execution_ns', 'native_request_ns', 'native_operation_ns', 'native_queue_ns')


def unknown(value):
    if isinstance(value, dict):
        return value.get('certainty') == 'unknown' or any(unknown(v) for v in value.values())
    return isinstance(value, list) and any(unknown(v) for v in value)


def start_selector(platform_name):
    return 'start' if platform_name == 'ios' else 'dev.visiontest.benchmark:id/start'


def valid_result(operation, payload, platform_name):
    if not isinstance(payload, dict) or payload.get('success') is False or payload.get('error') is not None:
        return False
    if operation == 'get_device_info':
        return evaluate('device_info', payload, {'platform': platform_name})['assertion_outcome'] == 'passed'
    if operation == 'get_interactive_elements':
        elements = payload.get('elements')
        return (payload.get('format') == 'compact-v1' and isinstance(elements, list)
                and any(isinstance(item, dict) and isinstance(item.get('selector'), dict)
                        and item['selector'].get('resourceId') == start_selector(platform_name)
                        for item in elements))
    if operation == 'flow':
        steps = payload.get('steps')
        return (isinstance(steps, list) and len(steps) == 2
                and all(isinstance(step, dict) and step.get('status') == 'succeeded'
                        and valid_result('wait_for_element', step.get('result'), platform_name)
                        for step in steps))
    return payload.get('found') is True and payload.get('resourceId') == start_selector(platform_name)


def measure(prefix, command, *, mode, phase, timeout_ms, env, trace_path=None):
    argv = list(prefix) + (['--standalone'] if mode == 'standalone' else [])
    if trace_path is not None:
        argv += ['--trace-performance', str(trace_path)]
    started_at_ns = time.time_ns()
    start = time.perf_counter_ns()
    result = run_process(argv + command, timeout_ms, env)
    end = time.perf_counter_ns()
    try:
        payload = json.loads(result['stdout'])
    except (TypeError, json.JSONDecodeError):
        payload = None
    platform_name = command[command.index('-p') + 1] if '-p' in command else None
    failed = not valid_result(command[0], payload, platform_name)
    row = {**result, 'started_at_ns': started_at_ns, 'start_ns': start, 'end_ns': end,
           'duration_ms': result['duration_ns'] / 1e6, 'mode': mode, 'phase': phase,
           'command': command, 'uncertain': result['timed_out'] or unknown(payload)
           or 'uncertain' in result['stderr'].lower(), 'operation_failed': failed}
    attach_trace(trace_path, [row])
    return row


def measure_mcp(session, platform_name, name, phase):
    ios = platform_name == 'ios'
    args = {}
    if name == 'command':
        tool = platform_name + '_get_device_info'
    else:
        tool = 'ios_' if ios else ''
        if name == 'compact':
            tool += 'get_interactive_elements'
            args = {'compact': True}
        else:
            tool += 'wait_for_element'
            args = {'resourceId': start_selector(platform_name),
                    'timeoutMs': 5000}
            if ios:
                args['bundleId'] = 'dev.visiontest.benchmark'
    started_at_ns = time.time_ns()
    start = time.perf_counter_ns()
    try:
        result = session.call_tool(tool, args)
    except McpProtocolError as exc:
        transport_timeout = isinstance(exc, McpTimeoutError)
        result = {'isError': True, 'failure': str(exc), 'transport_timeout': transport_timeout}
    else:
        transport_timeout = False
    end = time.perf_counter_ns()
    payload = _public_payload(result)
    timeout = transport_timeout or (isinstance(payload, str) and 'ERR_TIMEOUT' in payload)
    operation = tool.removeprefix(platform_name + '_')
    failed = result.get('isError') is True or not valid_result(operation, payload, platform_name)
    return dict(mode='mcp', phase=phase, command=[tool, args], started_at_ns=started_at_ns,
                start_ns=start, end_ns=end, duration_ns=end-start, duration_ms=(end-start)/1e6,
                response=result, exit_code=None, timed_out=timeout, operation_failed=failed,
                uncertain=transport_timeout or unknown(payload) or
                (isinstance(payload, str) and 'uncertain' in payload.lower()))


def summarize(group, window=None):
    good = [r for r in group if (r.get('mode') == 'mcp' or r.get('exit_code') == 0)
            and not any(r.get(k) for k in ('setup_error', 'operation_failed', 'timed_out', 'uncertain'))]

    def stats(key):
        values = [r[key] for r in good if r.get(key) is not None]
        return summarize_durations(values) if values else {}
    result = {**{key+'_ms': value for key, value in stats('duration_ms').items()},
              'samples': len(group), 'failures': len(group)-len(good),
              'setup_failures': sum(bool(r.get('setup_error')) for r in group),
              'timeouts': sum(bool(r.get('timed_out')) for r in group),
              'uncertain': sum(bool(r.get('uncertain')) for r in group),
              'incomplete_traces': sum(r.get('trace_complete') is False for r in group),
              'rss_kib': [r.get('rss_kib') for r in group],
              'stages': {key: stats(key) for key in (*TIMINGS, 'native_http_count', 'health_count')}}
    timed = [r for r in (window or group) if r.get('phase') in ('workflow', 'overlap')]
    if timed:
        seconds = (max(r['end_ns'] for r in timed) - min(r['start_ns'] for r in timed)) / 1e9
        if seconds > 0:
            result.update(elapsed_s=seconds, successes_per_second=len(good)/seconds)
    return result


def rss_kib(pid):
    if pid is None:
        return None
    result = run_process(['/bin/ps', '-o', 'rss=', '-p', str(pid)], 2000)
    try:
        return int(result['stdout'].strip())
    except ValueError:
        return None


def prepare_fixture(prefix, *, platform_name, target, timeout_ms, env):
    """Reset only the installed synthetic fixture, after single-target validation."""
    started = time.perf_counter_ns()
    processes = []
    def observe(argv, timeout_ms=timeout_ms, env=env):
        result = run_process(argv, timeout_ms, env)
        processes.append({'argv': argv, **result})
        return result
    def require(argv, allowed=(0,)):
        result = observe(argv)
        if result['timed_out'] or result['exit_code'] not in allowed:
            raise ValueError(f"fixture setup failed (exit {result['exit_code']}): {result['stderr']}")
        return result
    error = None
    try:
        identity = 'dev.visiontest.benchmark'
        if platform_name == 'android':
            inventory = require(['adb', 'devices'])
            available = [line.split()[0] for line in inventory['stdout'].splitlines()[1:]
                         if len(line.split()) >= 2 and line.split()[1] == 'device']
        else:
            inventory = require(['xcrun', 'simctl', 'list', 'devices', 'booted', '-j'])
            data = json.loads(inventory['stdout'])
            available = [device['udid'] for devices in data.get('devices', {}).values()
                         for device in devices if device.get('state') == 'Booted']
        validate_target(platform_name, target, available)
        if platform_name == 'android':
            installed = require(['adb', '-s', target, 'shell', 'pm', 'path', identity])
            if not installed['stdout'].strip().startswith('package:'):
                raise ValueError('synthetic fixture is not installed on the selected target')
            require(['adb', '-s', target, 'shell', 'am', 'force-stop', identity])
            require(['adb', '-s', target, 'shell', 'am', 'start', '-n', identity + '/.MainActivity',
                     '--es', 'scenario', 'navigation', '--es', 'language', 'en'])
        else:
            installed = require(['xcrun', 'simctl', 'get_app_container', target, identity, 'app'])
            if not installed['stdout'].strip():
                raise ValueError('synthetic fixture is not installed on the selected target')
            require(['xcrun', 'simctl', 'terminate', target, identity], allowed=(0, 3))
            require(['xcrun', 'simctl', 'launch', target, identity, 'navigation', 'en'])
        ready, error = wait_fixture_ready({'fixtureScenario': 'navigation', 'timeoutMs': timeout_ms},
            {'platform': platform_name, 'fixtureIdentity': identity, 'cliPrefix': prefix + ['--standalone']},
            env, runner=observe)
        if not ready and error is None:
            error = 'fixture readiness failed'
    except (ValueError, KeyError, json.JSONDecodeError) as failure:
        error = str(failure)
    return {'setup_duration_ns': time.perf_counter_ns() - started, 'setup_error': error,
            'setup_processes': processes, 'setup_native_counts': 'not_traced'}


def load(prefix, commands, session, platform_name, env, output, timeout_ms, seconds, pids, record, setup):
    """Run closed-loop clients. Only one thread ever drives the stdio session."""
    prepared = setup()
    record(dict(mode='load', phase='setup', case='navigation', **prepared))
    if prepared['setup_error']:
        return

    def request(mode, name, phase, index, lane):
        if mode == 'mcp':
            row = measure_mcp(session, platform_name, name, phase)
        else:
            trace = output / f'{phase}-{lane}-{index}.trace.jsonl'
            row = measure(prefix, commands[name], mode=mode, phase=phase, timeout_ms=timeout_ms,
                          env=env, trace_path=trace)
        row.update(case=name, iteration=index, lane=lane)
        return row

    cli = ('command', 'compact', 'flow')
    mcp = ('command', 'compact', 'wait', 'wait')
    for mode, sequence in [('daemon', cli * 4), ('mcp', mcp * 3)]:
        for i, name in enumerate(sequence):
            record(request(mode, name, 'workflow', i, mode))

    journal_lock = Lock()

    def run_lane(mode, name, index, lane):
        row = request(mode, name, 'overlap', index, lane)
        # Executor shutdown drains submitted work even if Ctrl-C interrupts the main thread.
        with journal_lock:
            record(row)

    with monitor(output / 'resources.jsonl', pids, interval=1, idle=3):
        with ThreadPoolExecutor(max_workers=3) as pool:
            deadline = time.monotonic() + seconds
            index = 0
            while index == 0 or time.monotonic() < deadline:
                # A round starts two CLI clients and one stdio call together.
                jobs = [pool.submit(run_lane, mode, seq[index % len(seq)], index, lane)
                        for lane, mode, seq in [('cli1', 'daemon', cli), ('cli2', 'daemon', cli),
                                                ('mcp', 'mcp', mcp)]]
                for job in jobs:
                    job.result()
                index += 1


def run_session(prefix, commands, platform_name, target, env, output, timeout_ms, repetitions,
                seconds, pid, record, prepare):
    trace = output / 'mcp.trace.jsonl'
    calls = []

    def setup():
        return prepare(prefix, platform_name=platform_name, target=target, timeout_ms=timeout_ms, env=env)

    def save(row):
        if row['mode'] == 'mcp' and 'response' in row:
            calls.append(row)
        record(row)
        if row.get('response', {}).get('transport_timeout'):
            raise McpProtocolError('MCP session terminated after a transport timeout')
        if 'failure' in row.get('response', {}) and session.process.poll() is not None:
            raise McpProtocolError('MCP process exited during collection')

    try:
        with McpSession(prefix + ['serve'], timeout_ms,
                        {**env, 'VISIONTEST_TRACE_PERFORMANCE': str(trace.resolve())}) as session:
            session.initialize()
            session.list_tools()
            record(dict(mode='mcp', phase='initialize', case='session', **session.timings))
            seen = set()
            for index in range(repetitions + 1):
                prepared = setup()
                for step, name in enumerate(('command', 'compact', 'wait', 'wait')):
                    phase = 'subsequent' if name in seen else 'first_use'
                    if prepared['setup_error']:
                        row = dict(mode='mcp', phase=phase, duration_ns=None, duration_ms=None,
                                   trace_complete=False, timed_out=False, uncertain=False)
                    else:
                        row = measure_mcp(session, platform_name, name, phase)
                        seen.add(name)
                    row.update(case=name, iteration=index, step=step, rss_kib=rss_kib(session.process.pid),
                               **prepared)
                    save(row)
            pids = {'mcp': session.process.pid}
            if pid:
                pids['daemon'] = pid
            load(prefix, commands, session, platform_name, env, output, timeout_ms, seconds, pids, save, setup)
    except (McpProtocolError, OSError) as exc:
        record(dict(mode='mcp', phase='session_error', case='session', operation_failed=True,
                    timed_out=isinstance(exc, McpTimeoutError), failure=str(exc)))
    attach_trace(trace, calls)


def report(samples):
    groups = {}
    for row in samples:
        phase, mode = row['phase'], row['mode']
        if phase in ('idle_rss', 'initialize') or (phase == 'setup' and not row['setup_error']):
            continue
        if phase in ('workflow', 'overlap'):
            groups.setdefault(f'{phase}/{mode}', []).append(row)
            if phase == 'overlap':
                groups.setdefault('overlap/all', []).append(row)
        else:
            prefix = '' if phase == 'subsequent' else phase + '/'
            groups.setdefault(f"{prefix}{row['case']}/{mode}", []).append(row)
    return {key: summarize(group, groups['overlap/all'] if key.startswith('overlap/') else None)
            for key, group in groups.items()}


def collect(prefix, *, platform_name, target, output, repetitions, timeout_ms, env,
            execute=measure, prepare=prepare_fixture, load_seconds=None):
    """Collect paired fresh CLI processes and optionally a persistent MCP session."""
    output.mkdir(mode=0o700, parents=True, exist_ok=False)
    samples = []
    measured_modes = ['standalone', 'daemon']

    def control(*args):
        return run_process(prefix + ['daemon', *args], timeout_ms, env)
    def status():
        result = control('status', '--json')
        return json.loads(result['stdout']) if result['exit_code'] == 0 else {}
    def host_registered():
        runtime = env.get('VISIONTEST_DAEMON_DIR')
        if runtime:
            return (Path(runtime) / 'ready.json').exists()
        return status().get('running', False)

    selector = start_selector(platform_name)
    wait_step = f'wait_for_element --resource-id {selector} --timeout 5000'
    if platform_name == 'ios':
        wait_step += ' --bundle-id dev.visiontest.benchmark'
    commands = {'command': ['get_device_info', '-p', platform_name, '--json'],
                'flow': ['flow', '-p', platform_name, '--step', wait_step, '--step', wait_step, '--json'],
                'compact': ['get_interactive_elements', '-p', platform_name, '--compact', '--json']}
    with private_output(output / 'samples.jsonl') as stream:
        def record(row):
            samples.append(row)
            print(json.dumps(row, sort_keys=True), file=stream, flush=True)
        try:
            for name, command in commands.items():
                for mode in measured_modes:
                    control('stop')
                    # Stop acknowledges before cleanup; wait for metadata removal without starting work.
                    deadline = time.monotonic() + 35
                    while host_registered() and time.monotonic() < deadline:
                        time.sleep(.05)
                    if host_registered():
                        raise RuntimeError('Owned benchmark daemon did not release its registration')
                    if mode == 'daemon':
                        started = time.perf_counter_ns()
                        result = control('start')
                        record({**result, 'duration_ms': (time.perf_counter_ns() - started) / 1e6,
                                'mode': mode, 'phase': 'cold_host', 'command': ['daemon', 'start'],
                                'case': name, 'uncertain': False, 'rss_kib': rss_kib(status().get('pid'))})
                    dispatched = False
                    for index in range(repetitions + 1):
                        trace = output / f'{name}-{mode}-{index}.trace.jsonl'
                        setup = prepare(prefix, platform_name=platform_name, target=target, timeout_ms=timeout_ms, env=env)
                        phase = 'subsequent' if dispatched else 'first_use'
                        if setup['setup_error']:
                            row = {'duration_ns': None, 'duration_ms': None, 'exit_code': None, 'stdout': '',
                                   'stderr': '', 'timed_out': False, 'mode': mode, 'phase': phase,
                                   'command': command, 'uncertain': False, 'trace_complete': False}
                        else:
                            dispatched = True
                            row = execute(prefix, command, mode=mode, phase=phase,
                                          timeout_ms=timeout_ms, env=env, trace_path=trace)
                        row.update(case=name, iteration=index, rss_kib=rss_kib(status().get('pid')), **setup)
                        record(row)
                    if mode == 'daemon':
                        time.sleep(1)
                        record({'mode': mode, 'phase': 'idle_rss', 'case': name,
                                'rss_kib': rss_kib(status().get('pid')), 'command': [], 'uncertain': False})
            if load_seconds is not None:
                run_session(prefix, commands, platform_name, target, env, output, timeout_ms,
                            repetitions, load_seconds, status().get('pid'), record, prepare)
        finally:
            control('stop')
    # Preserve the flushed journal until the persistent trace has been finalized and joined.
    joined = output / 'joined.tmp'
    with private_output(joined) as stream:
        for row in samples:
            print(json.dumps(row, sort_keys=True), file=stream)
    joined.replace(output / 'samples.jsonl')
    summary = report(samples)
    with private_output(output / 'summary.json') as stream:
        stream.write(json.dumps(summary, indent=2) + '\n')
    return summary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--platform', choices=['android', 'ios'], required=True)
    parser.add_argument('--target', required=True, help='Sole Android serial or booted iOS simulator UDID')
    parser.add_argument('--native-cli', type=Path, default=Path('build/visiontest'))
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--repetitions', type=int, default=10)
    parser.add_argument('--timeout-ms', type=int, default=60000)
    parser.add_argument('--load-seconds', type=int, default=60)
    args = parser.parse_args()
    if args.repetitions < 1 or args.timeout_ms < 1 or args.load_seconds < 1:
        parser.error('repetitions, load duration and timeout must be positive')
    binary = args.native_cli.resolve()
    with tempfile.TemporaryDirectory(prefix='vtd-', dir='/tmp') as runtime:
        env = {**os.environ, 'VISIONTEST_DAEMON_DIR': runtime, 'VISIONTEST_TRACE_PERFORMANCE': ''}
        summary = collect([str(binary)], platform_name=args.platform,
                          target=args.target, output=args.output, repetitions=args.repetitions,
                          timeout_ms=args.timeout_ms, env=env, load_seconds=args.load_seconds)
    provenance = {'host': platform.platform(), 'python': platform.python_version(),
                  'native_cli_version': run_process([str(binary), '--version'], 5000)['stdout'].strip(),
                  'platform': args.platform,
                  'target': args.target, 'repetitions': args.repetitions, 'timeout_ms': args.timeout_ms,
                  'load_seconds': args.load_seconds, 'sample_interval_s': 1, 'idle_seconds': 3,
                  'native_cli_sha256': hashlib.sha256(binary.read_bytes()).hexdigest(),
                  'git_commit': run_process(['git', 'rev-parse', 'HEAD'], 2000)['stdout'].strip(),
                  'worktree': run_process(['git', 'status', '--porcelain'], 2000)['stdout'],
                  'limitations': ['Synthetic fixture reset/readiness precedes each read-only sample or sequence; setup native calls are untraced.',
                                   'RSS is host resident set after completion, not peak client RSS.',
                                   'Native HTTP and health spans are reported without subtracting admission costs.',
                                   'Short local pilot; no hardware-independent speed threshold.']}
    with private_output(args.output / 'environment.json') as stream:
        stream.write(json.dumps(provenance, indent=2) + '\n')
    print(json.dumps(summary, indent=2))


if __name__ == '__main__':
    main()
