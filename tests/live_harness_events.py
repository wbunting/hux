"""Drive actual Hux PTYs over chat.action, with deterministic offline provider processes.

Run: python3 tests/live_harness_events.py [path/to/hux]
"""
import json
import os
import tempfile
from live_chat_api import HERE, act, last_assistant, ok, run, texts, wait_phase


def submit(inbox, number):
    state = wait_phase(inbox, ['idle'])
    result = act(inbox, state, f'turn-{number}', {'type': 'submit', 'text': f'turn {number}'})
    assert 'result' in result, result


def finished(inbox, number):
    return wait_phase(inbox, ['idle'], pred=lambda s: len(texts(s, 'user')) >= number)


def claude(inbox, work):
    gate = os.path.join(work, 'resume')
    os.mkfifo(gate)
    with open(gate, 'r+b', buffering=0) as pipe:
        submit(inbox, 1)
        state = wait_phase(inbox, ['working'], pred=lambda s: s['status'].get('activity') == 'Claude retry 1/3')
        ok('out_of_credits' not in json.dumps(state), 'allowed quota is quiet during retry')
        pipe.write(b'1')
        state = finished(inbox, 1)
    ok(last_assistant(state) == 'start here next end', 'mixed streamed and snapshot blocks appear exactly once')
    ok('Switched to backup model' in json.dumps(state) and 'Claude retry' not in json.dumps(state), 'fallback shown, retry cleared')
    for n in (2, 3):
        submit(inbox, n)
        state = finished(inbox, n)
        ok('internal abort' not in json.dumps(state) and 'Error:' not in json.dumps(state), f'interruption {n} is not a failure')
    submit(inbox, 4)
    state = json.dumps(finished(inbox, 4))
    ok(all(t in state for t in ['specific failure', 'second detail', 'No model available']), 'terminal details and refusal visible')


def answer(inbox, title, value=None):
    state = wait_phase(inbox, ['working', 'blocked'], pred=lambda s: (s['pending'].get('dialog') or {}).get('title') == title)
    dialog = state['pending']['dialog']
    if value == 'Blue':
        ok(dialog['options'] == ['Blue', 'Red'] and 'Choose color' in json.dumps(state), 'options and live plan delivered')
    response = {'response': 'cancelled'} if value is None else {'response': 'value', 'value': value}
    result = act(inbox, state, dialog['request_id'], {'type': 'dialog', 'request_id': dialog['request_id'], 'response': response})
    assert 'result' in result, result


def codex(inbox, work):
    submit(inbox, 1)
    answer(inbox, 'Pick one', 'Blue')
    answer(inbox, 'Name it', 'Ocean')
    state = finished(inbox, 1)
    ok(last_assistant(state) == 'answers verified 1' and 'leaked child' not in json.dumps(state), 'child output isolated; parent finishes after both answers')
    ok('Codex retrying' in json.dumps(state) and not state['status']['rate_limited'], 'retry warning does not block')
    ok(json.dumps(state['items'], ensure_ascii=False).count('✓ Choose color') == 1, 'one completed plan')
    submit(inbox, 2)
    state = finished(inbox, 2)
    ok(json.dumps(state['items']).count('terminal problem') == 1, 'terminal error not duplicated')
    submit(inbox, 3)
    answer(inbox, 'Cancel me')
    ok(last_assistant(finished(inbox, 3)) == 'answers verified 3', 'cancel returns empty answers and preserves string id')


for driver, scenario in [('claude-stream-json', claude), ('codex-app-server', codex)]:
    with tempfile.TemporaryDirectory(prefix='he-', dir='/var/tmp') as root:
        run(root, driver=driver, command=['python3', os.path.join(HERE, 'fixtures', 'harness_events.py'), scenario.__name__], scenario=scenario)
