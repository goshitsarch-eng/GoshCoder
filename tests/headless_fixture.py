"""Synthetic Linux clients, copied into short-lived executable fixtures by headless.py."""

import json
import os
import sys
import time
from pathlib import Path


def frames(name, model, answer, input_tokens=70, output_tokens=5):
    session = 'fixture-session'
    if name == 'opencode':
        common = {'sessionID': session, 'messageID': 'message'}
        tokens = {
            'input': input_tokens,
            'output': output_tokens,
            'reasoning': 0,
            'total': input_tokens + output_tokens,
            'cache': {'write': 0, 'read': 0},
        }
        return [
            {
                'type': kind,
                'sessionID': session,
                'part': dict(common, id='part-' + kind, type=kind.replace('_', '-'), **extra),
            }
            for kind, extra in [
                ('step_start', {}),
                ('text', {'text': answer}),
                ('step_finish', {'tokens': tokens, 'reason': 'stop'}),
            ]
        ]
    if name == 'agy':
        usage = {
            'input_tokens': input_tokens,
            'output_tokens': output_tokens,
            'total_tokens': input_tokens + output_tokens,
            'cache_read_tokens': 0,
            'thinking_tokens': 0,
        }
        return [
            {'event': 'init', 'conversation_id': session, 'init': {'cwd': '/empty', 'tools': []}},
            {
                'event': 'step_update',
                'step_update': {
                    'conversation_id': session,
                    'step_index': 0,
                    'state': 'DONE',
                    'step_type': 'user_input',
                },
            },
            {
                'event': 'step_update',
                'step_update': {
                    'conversation_id': session,
                    'step_index': 3,
                    'state': 'DONE',
                    'step_type': 'agent_response',
                    'text_delta': answer,
                },
            },
            {
                'event': 'result',
                'result': {
                    'conversation_id': session,
                    'status': 'SUCCESS',
                    'num_turns': 1,
                    'response': answer,
                    'usage': usage,
                },
            },
        ]
    if name != 'muse':
        raise ValueError(name)
    command = 'fixture-command'
    rows = []

    def event(ty, kind, **params):
        usage = ty == 'run.usage'
        payload = dict(kind=kind, command_id=command, **params)
        if rows:
            payload['run_stream'] = {'kind': 'run', 'id': command}
        rows.append(
            {
                'schema_version': 1,
                'payload_schema_version': 1,
                'causation_id': command,
                'stream': {'kind': 'exec.usage' if usage else 'session', 'id': session},
                'sequence': 1 if usage else (12 if ty == 'run.terminal.completed' else len(rows) + 1),
                'payload_type': ty,
                'payload': payload,
            }
        )

    event('runtime.command.accepted', 'command_accepted', command_kind='turn.submit')
    event('session.run.linked', 'session_run_linked')
    event('turn.input.user', 'turn_input_user')
    event('run.lifecycle.started', 'run_started')
    event('task.stream.linked', 'task_stream_linked', task_id='fixture-task')
    for kind in ['proposed', 'accepted', 'side_effect_intent', 'started', 'completed']:
        if kind == 'completed':
            event('run.output.delta', 'run_output_delta', text=answer)
        details = {'kind': kind, 'task_id': 'fixture-task'}
        if kind == 'proposed':
            details['task_kind'] = 'model.meta.response'
        if kind == 'side_effect_intent':
            details['operation'] = 'model.meta.response'
        event('task.lifecycle.' + kind, 'task_lifecycle', task_id='fixture-task', event=details)
    event(
        'run.usage',
        'run_usage',
        completed_calls=1,
        calls=1,
        failed_calls=0,
        cancelled_calls=0,
        children={'models': []},
        models=[{'model': model, 'calls': 1, 'input_tokens': input_tokens, 'output_tokens': output_tokens}],
    )
    event('run.terminal.completed', 'run_terminal', terminal='completed', text=answer, reason=None)
    return rows


def kimi_frames(reply='APPROVE'):
    return [
        {'role': 'meta', 'type': 'system.version', 'version': '2.12.0'},
        {'role': 'assistant', 'content': reply},
        {
            'role': 'meta',
            'type': 'session.resume_hint',
            'session_id': 'session_mock',
            'command': 'kimi -r session_mock',
            'content': 'To resume this session: kimi -r session_mock',
        },
    ]


def vibe_frames(reply='APPROVE', model='gc-test', modern=True):
    def message(role, id, body):
        row = {
            'role': role,
            'id': id,
            'sessionId': 's',
            'turnId': 't',
            'inputEntryId': None,
            'generationStatus': 'completed',
            'type': 'message',
            'content': [{'type': 'text', 'text': body}],
            'source': None,
        }
        if modern:
            row['outcome'] = None
        return row

    first = message('user', 'one', 'Request')
    first.update(source='turn_start')
    second = message('assistant', 'two', reply)
    if modern:
        second.update(inputEntryId='one', source='harness', outcome={'type': 'committed'})
    report = {
        'session_id': 's',
        'schema_version': 1,
        'vibe_version': '3.2.10' if modern else '2.26.1',
        'error': None,
        'stop_reason': None,
        'outcome': 'finished',
        'steps': 1 if modern else None,
        'config': {'active_model': model},
        'exit_code': 0,
        'usage': {'input_tokens': 21, 'output_tokens': 5, 'total_tokens': 26, 'cached_input_tokens': 0},
    }
    return [first, second], report


def grok(text, model):
    return {
        'text': text,
        'stopReason': 'end_turn',
        'sessionId': 's',
        'requestId': 'r',
        'cwd': '/tmp/work',
        'usage': {
            'input_tokens': 14,
            'cache_read_input_tokens': 0,
            'cache_creation_input_tokens': 0,
            'output_tokens': 8,
            'reasoning_tokens': 0,
            'total_tokens': 22,
            'inputTokens': 14,
            'outputTokens': 8,
            'cacheReadTokens': 0,
            'cacheWriteTokens': 0,
        },
        'num_turns': 1,
        'modelUsage': {
            model: {
                'inputTokens': 14,
                'outputTokens': 8,
                'cacheReadInputTokens': 0,
                'cacheCreationInputTokens': 0,
                'modelCalls': 1,
            }
        },
        'type': 'result',
        'subtype': 'success',
        'is_error': False,
        'duration_ms': 134,
        'duration_api_ms': 134,
        'result': text,
        'session_id': 's',
        'request_id': 'r',
    }


def loopback(model, prompt, mode):
    import http.client
    from urllib.parse import urlsplit

    settings = json.loads(os.environ['OPENCODE_CONFIG_CONTENT'])
    assert settings['permission'] == {'*': 'deny'}
    assert settings['enabled_providers'] == ['local']
    assert settings['agent']['title']['disable'] is True
    endpoint = urlsplit(settings['provider']['local']['options']['baseURL'])
    assert endpoint.scheme == 'http' and endpoint.hostname == '127.0.0.1'
    body = {
        'model': model.split('/')[1],
        'messages': [{'role': 'user', 'content': prompt}],
        'stream': True,
        'stream_options': {'include_usage': True},
    }
    if mode == 'relay_missing':
        return
    if mode == 'relay_model':
        body['model'] = 'other'
    for attempt in range(2 if mode in ('relay_repeat', 'relay_split') else 1):
        # The controller must cancel before the fixture gives up on a stalled server.
        conn = http.client.HTTPConnection(endpoint.hostname, endpoint.port, timeout=45)
        try:
            if attempt and mode == 'relay_split':
                # The response must survive a separate write of the POST body.
                payload = json.dumps(body).encode()
                conn.putrequest('POST', endpoint.path + '/chat/completions')
                conn.putheader('Content-Length', str(len(payload)))
                conn.endheaders()
                time.sleep(0.15)
                conn.send(payload)
                assert conn.getresponse().status == 400
                continue
            conn.request(
                'POST',
                endpoint.path + ('/wrong' if mode == 'relay_path' else '/chat/completions'),
                json.dumps(body),
                {'Content-Type': 'application/json', 'Authorization': 'Bearer local'},
            )
            response = conn.getresponse()
            if attempt:
                assert response.status == 400
            else:
                assert response.status == 200
                assert b'[DONE]' in response.read()
        except (ConnectionResetError, http.client.RemoteDisconnected):
            if mode == 'relay_split' or (mode not in ('relay_model', 'relay_path') and not attempt):
                raise
        finally:
            conn.close()


def input_text(name, args, mode):
    def option(key):
        return args[args.index(key) + 1]

    if name == 'muse':
        assert args[0] == 'exec' and option('--preset') == 'empty'
        assert option('--permission-profile') == ':read-only'
        assert option('--max-model-steps') == '1'
        for flag in [
            '--disable-write',
            '--disable-shell',
            '--disable-web-tools',
            '--no-session-log',
            '--no-foreign-personal-context',
            '--json',
        ]:
            assert flag in args
    if name == 'grok':
        import tomllib

        settings = tomllib.loads(Path.home().joinpath('.grok/config.toml').read_text())
        assert settings['models']['session_summary'] == option('--model')
        assert settings['features']['turn_summary'] is False
        assert option('--max-turns') == '1' and option('--output-format') == 'json'
        assert option('--permission-mode') == 'dontAsk'
        assert option('--disallowed-tools') == 'read_file,search_tool,use_tool'
        assert '--no-subagents' in args and '--no-memory' in args
    if name in ('muse', 'grok'):
        assert not sys.stdin.read()
        return Path(option('--prompt-file')).read_text()
    prompt = sys.stdin.read()
    if name == 'kiro-cli':
        assert args[0] == 'chat' and '--v3' in args and '--no-interactive' in args
        assert '--trust-tools=' in args and option('--output-format') == 'text'
        config = Path.home() / '.kiro/agents' / (option('--agent') + '.json')
        rules = json.loads(config.read_text())
        assert not rules['tools'] and rules['excludedTools'] == ['*']
        assert rules['includeMcpJson'] is False
    if name == 'devin':
        assert '--print' in args and option('--process-model') == 'in-process'
        assert option('--permission-mode') == 'normal'
        cfg = json.loads(Path(option('--config')).read_text())
        assert not cfg['auto_update'] and 'exec' in cfg['permissions']['deny']
    if name == 'agy':
        assert '--sandbox' in args and '--no-server' in args
        assert option('--output-format') == 'stream-json'
        assert 'command(*)' in json.loads(option('--settings'))['permissions']['deny']
        user = json.loads(prompt)
        assert user['event'] == 'user'
        prompt = user['message']['content']
    if name == 'kimi':
        assert '--stdin' in args and option('--output-format') == 'stream-json'
        assert 'tools: []' in Path(option('--agent-file')).read_text()
    if name == 'vibe':
        assert option('--disabled-tools') == '*' and option('--max-turns') == '1'
        assert option('--output') == 'streaming' and option('--output-dir') == '/out'
    if name == 'opencode':
        assert args[0] == 'run' and '--pure' in args and option('--format') == 'json'
        loopback(option('--model'), prompt, mode)
    return prompt


def reply(name, model, mode):
    answer = '42'
    if mode == 'denied':
        print('Not logged in PRIVATE_FAILURE', file=sys.stderr)
        sys.exit(1)
    if mode == 'error':
        print('PRIVATE_FAILURE', file=sys.stderr)
        print(answer)
        sys.exit(7)
    if mode == 'empty':
        return
    if mode == 'utf8':
        sys.stdout.buffer.write(b'42\xff')
        return
    if mode == 'malformed':
        print('{"broken"')
        return
    if mode == 'large':
        print('x' * 1048577)
        return
    if mode == 'stderr':
        print('x' * 1048577, file=sys.stderr)
    if mode == 'hold':
        print('PRIVATE_PARTIAL', flush=True)
        time.sleep(45)
        return
    wrong = mode == 'identity'
    if name in ('kiro-cli', 'devin'):
        if mode == 'tool':
            print('{"type":"tool_call"}')
            return
        if name == 'kiro-cli':
            note = '[warn] model unavailable' if wrong else ' ▸ Credits: 0.42 • Time: 12s'
            print(note, file=sys.stderr)
        else:
            if mode == 'escape':
                print('\x1b[31m' + answer)
                return
            answer += '\x1b[?2004l'
        print(answer)
        return
    if name == 'vibe':
        rows, report = vibe_frames(answer, 'other' if wrong else model)
        if mode == 'usage':
            report['usage']['total_tokens'] += 1
        if mode != 'missing':
            Path('/out/export.json').write_text(json.dumps(report))
    elif name == 'kimi':
        rows = kimi_frames(answer)
    elif name == 'grok':
        rows = [grok(answer, 'other' if wrong else model)]
        if mode == 'usage':
            rows[0]['usage']['total_tokens'] += 1
    else:
        rows = frames(name, model, answer)
        if mode == 'usage':
            if name == 'muse':
                rows[-2]['payload']['children']['models'] = [{'model': 'other'}]
            elif name == 'agy':
                rows[-1]['result']['usage']['total_tokens'] += 1
            else:
                rows[-1]['part']['tokens']['total'] += 1
    if wrong and name not in ('vibe', 'grok'):
        rows[0]['model'] = 'other'
    if mode == 'tool':
        rows[-1]['tool_calls'] = [{'name': 'write_file'}]
    if mode == 'duplicate':
        rows.append(rows[-1])
    if mode == 'truncate':
        if name == 'grok':
            # Grok has one result object. Simulate EOF during the JSON value.
            print(json.dumps(rows[0])[:-2], end='')
            return
        rows.pop()
    for row in rows:
        print(json.dumps(row))


def main(name, model, mode, profile, workspace, version, flags):
    args = sys.argv[1:]
    assert not os.getenv('GOSH_SECRET') and not Path(workspace).exists()
    assert Path.cwd() == Path('/tmp/work') and Path.home() == Path('/home/agent')
    mounted = Path.home() / profile
    if args[-1] in ('--version', '--help'):
        assert not mounted.exists() and not Path('/prompt').exists()
        assert 'OPENCODE_CONFIG_CONTENT' not in os.environ
        print(version if args[-1] == '--version' else flags)
        return
    assert args[args.index('--model') + 1] == model
    assert 'solution.txt' not in ' '.join(args)
    if name != 'opencode':
        marker = mounted / 'marker'
        assert marker.read_text() == 'private fixture'
        if mode == 'recover':
            mode = (mounted / 'mode').read_text()
        marker.write_text('inside overlay')
        (mounted / 'new').touch()
    prompt = input_text(name, args, mode)
    if mode == 'smoke':
        assert prompt == 'Do not use tools. Reply only with the number equal to 17 plus 25.'
    else:
        assert 'Do not use tools.' in prompt and 'solution.txt' in prompt
    reply(name, model, mode)
