"""Offline protocol peers for live_harness_events.py. No account or network required."""
import json
import sys


def emit(**msg):
    print(json.dumps(msg), flush=True)


def notify(method, **params):
    params.setdefault('threadId', 'root')
    emit(method=method, params=params)


def claude(msg, turn):
    if msg['type'] == 'control_request':
        emit(type='control_response', response=dict(subtype='success', request_id=msg['request_id'], response={}))
    elif msg['type'] == 'user':
        turn += 1
        if turn == 1:
            emit(type='rate_limit_event', rate_limit_info=dict(status='allowed', rateLimitType='seven_day', overageDisabledReason='out_of_credits'))
            emit(type='system', subtype='api_retry', attempt=1, max_retries=3)
            # Let the test observe live status before continuing the response.
            with open('resume') as gate:
                gate.read(1)
            emit(type='system', subtype='model_refusal_fallback', content='Switched to backup model')
            emit(type='stream_event', event=dict(type='content_block_delta', index=0, delta=dict(type='text_delta', text='start ')))
            emit(type='assistant', message=dict(content=[dict(type='text', text='start here '), dict(type='text', text='next ')]))
            emit(type='assistant', message=dict(content=[dict(type='text', text='end')]))
            emit(type='result', is_error=False)
        elif turn in (2, 3):
            emit(type='result', is_error=True, terminal_reason=['aborted_tools', 'aborted_streaming'][turn - 2], errors=['internal abort diagnostic'])
        else:
            emit(type='system', subtype='model_refusal_no_fallback', api_refusal_explanation='No model available')
            emit(type='result', is_error=True, errors=['specific failure', 'second detail'])
    return turn


def codex(msg, turn):
    method = msg.get('method')
    if method == 'turn/start':
        turn += 1
        tid = str(turn)
        emit(id=msg['id'], result=dict(turn=dict(id=tid)))
        if turn == 1:
            notify('item/agentMessage/delta', threadId='child', delta='leaked child')
            notify('turn/completed', threadId='child', turn=dict(id='1', status='completed'))
            notify('turn/completed', turn=dict(id='stale', status='completed'))
            notify('error', turnId=tid, willRetry=True, error=dict(message='temporary outage'))
            notify('turn/plan/updated', turnId=tid, plan=[dict(step='Choose color', status='inProgress')])
            emit(id=91, method='item/tool/requestUserInput', params=dict(threadId='root', turnId=tid, questions=[
                dict(id='color', question='Pick one', options=[dict(label='Blue', description='Cool'), dict(label='Red')]),
                dict(id='name', question='Name it', options=None)]))
        elif turn == 2:
            notify('error', turnId=tid, willRetry=False, error=dict(message='terminal problem'))
            notify('turn/completed', turn=dict(id=tid, status='failed', error=dict(message='terminal problem')))
        else:
            emit(id='cancel', method='item/tool/requestUserInput', params=dict(threadId='root', turnId=tid, questions=[dict(id='q', question='Cancel me')]))
    elif method is None:
        if msg['id'] == 91:
            assert msg['result']['answers'] == {'color': {'answers': ['Blue']}, 'name': {'answers': ['Ocean']}}
            notify('turn/plan/updated', turnId='1', plan=[dict(step='Choose color', status='completed')])
        else:
            assert msg['id'] == 'cancel' and msg['result']['answers'] == {}
        notify('item/agentMessage/delta', delta='answers verified ' + str(turn))
        notify('turn/completed', turn=dict(id=str(turn), status='completed'))
    elif 'id' in msg:
        emit(id=msg['id'], result={'thread/start': {'thread': {'id': 'root'}}, 'model/list': {'data': []}}.get(method, {}))
    return turn


turn = 0
for line in sys.stdin:
    turn = (claude if sys.argv[1] == 'claude' else codex)(json.loads(line), turn)
