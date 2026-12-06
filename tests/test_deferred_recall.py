"""Deferred recall reuses one request at supported native delivery boundaries."""
import json
import re
from concurrent.futures import ThreadPoolExecutor
import os
import selectors
import shutil
from pathlib import Path
import signal
import sqlite3
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import SimpleNamespace
from urllib.parse import parse_qs, urlsplit

import pytest

from memento import bridge


@pytest.fixture
def client(tmp_path, monkeypatch):
    probe = SimpleNamespace(routes={}, calls=[], early_calls=[], active=0, maximum=0, children=[], gates=[])
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            parameters = parse_qs(urlsplit(self.path).query)
            query = parameters['q'][0]
            probe.calls.append(query)
            # A names-first early pass has its own route; without one it gets the ordinary
            # reply, as from a service without the early pass.
            early = parameters.get('early') == ['true'] and (query, 'early') in probe.routes
            if early:
                probe.early_calls.append(query)
            probe.active += 1
            probe.maximum = max(probe.maximum, probe.active)
            gate, payload = probe.routes.get((query, 'early') if early else query, (None, {'memories': []}))
            try:
                if gate is not None:
                    gate.wait(10)
                if isinstance(payload, int):  # An HTTP failure status, e.g. a 503 deadline.
                    self.send_error(payload)
                    return
                raw = bridge.encode(payload)
                self.send_response(200)
                self.send_header('Content-Length', str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)
            except OSError:
                pass
            finally:
                probe.active -= 1
        def log_message(self, *_args):
            pass
    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    thread = threading.Thread(target=server.serve_forever, kwargs={'poll_interval': .02}, daemon=True)
    thread.start()
    config = dict(uid=os.getuid(), client_uid='deferred-fixture', preset='pi',
                  url=f'http://127.0.0.1:{server.server_port}')
    path = tmp_path / 'runner.json'
    bridge.private_write(path, bridge.encode(config))
    probe.spool = bridge.Spool(path, config)
    original = bridge.kick_recall
    def launch(*args):
        child = original(*args)
        probe.children.append(child)
        return child
    monkeypatch.setattr(bridge, 'kick_recall', launch)
    try:
        yield probe
    finally:
        for gate in probe.gates:
            gate.set()
        for child in probe.children:
            try:
                child.wait(timeout=2)
            except subprocess.TimeoutExpired:
                child.terminate()
                child.wait(timeout=2)
        probe.spool.close()
        server.shutdown()
        server.server_close()
        thread.join()


def wait_for(check):
    deadline = time.monotonic() + 3
    while not check():
        assert time.monotonic() < deadline
        time.sleep(.01)


def receipts(spool):
    return [json.loads(raw) for raw, in spool.db.execute("SELECT body FROM outbox WHERE endpoint='/episodes'")
            if 'exposure' in json.loads(raw)['metadata']]


def test_existing_cache_migrates_once_under_concurrent_open_without_changing_cached_offer(tmp_path):
    config = dict(uid=os.getuid(), client_uid='upgrade-fixture', preset='pi', url='http://127.0.0.1:1')
    path = tmp_path / 'runner.json'
    bridge.private_write(path, bridge.encode(config))
    with sqlite3.connect(path.with_suffix('.bridge.sqlite3')) as db:
        db.execute('CREATE TABLE recall_cache(conversation TEXT PRIMARY KEY,query TEXT NOT NULL,context TEXT NOT NULL,shown TEXT NOT NULL,updated REAL NOT NULL)')
        db.execute("INSERT INTO recall_cache VALUES('s','original query','cached offer','[]',123)")
    def opened(_index):
        spool = bridge.Spool(path, config)
        try:
            return spool.db.execute('SELECT query,context,shown,updated,state FROM recall_cache').fetchone()
        finally:
            spool.close()
    with ThreadPoolExecutor(max_workers=4) as workers:
        assert list(workers.map(opened, range(4))) == [('original query', 'cached offer', '[]', 123, None)] * 4


def test_same_request_survives_three_seconds_and_offers_once_on_next_human_turn(client, monkeypatch):
    spool = client.spool
    gate = threading.Event()
    client.gates.append(gate)
    behavior = dict(applicability='When using this synthetic service.', conduct='Use its supported installer.',
                    exceptions=['Retain current human choices.'])
    client.routes['original topic'] = gate, {'memories': [dict(id='lesson', version=7,
        category='behavioral_suggestion', behavior=behavior)], 'client_revision': 'b' * 64}
    monkeypatch.setattr(bridge, 'CLIENT_REVISION', 'a' * 64)
    started = time.monotonic()
    pending = bridge.native(spool, dict(harness='pi', session_id='s', action='recall', query='original topic'))
    assert 2.5 <= time.monotonic() - started < 4
    assert pending['pending'] and 'error' not in pending and not pending['context']
    assert not receipts(spool)
    assert not spool.db.execute('SELECT 1 FROM recall_cache WHERE conversation=?', (bridge._UPDATE_NOTICE_KEY,)).fetchone()
    gate.set()
    client.children[0].wait(timeout=2)
    assert not receipts(spool)  # Completing retrieval is not an exposure.
    assert spool.db.execute("SELECT context FROM recall_cache WHERE conversation='s'").fetchone()[0] == ''
    offered = bridge.native(spool, dict(harness='pi', session_id='s', action='recall', query='different topic'))
    assert offered['query'] == 'original topic'
    assert 'Delayed recall for an earlier request: "original topic"' in offered['context']
    assert all(value in offered['context'] for value in (behavior['applicability'], behavior['conduct'], *behavior['exceptions']))
    assert len((offered['update_notice'] + '\n' + offered['context']).encode()) <= bridge.CONTEXT_BYTES
    assert receipts(spool)[0]['metadata']['exposure'] == [['lesson', 7]]
    peer = bridge.automatic(spool, 's', '[HERDR AGENT MESSAGE] peer result', harness='pi')
    assert peer['context'] == offered['context']
    assert len(receipts(spool)) == 1 and 'update_notice' not in peer
    assert bridge.recall_anchor(spool, 's') == 'different topic'
    client.children[-1].wait(timeout=2)
    assert 'ready' not in bridge.recall_state(spool, 's')  # Current healthy-empty result was consumed in its turn.
    assert not offered.get('pending')
    assert client.calls == ['original topic', 'different topic']
    assert len(receipts(spool)) == 1


def test_current_second_and_third_queries_receive_own_memories_after_first_is_deferred(client, monkeypatch):
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .01)
    gate = threading.Event()
    client.gates.append(gate)
    client.routes['first query'] = gate, {'memories': [dict(id='old-lesson', version=1,
        category='behavioral_suggestion', behavior=dict(applicability='For the old query.',
            conduct='Use its old context.', exceptions=['Respect the current request.']))]}
    client.routes['second query'] = None, {'memories': [{'id': 'second-memory', 'text': 'Second topic only.'}]}
    client.routes['third query'] = None, {'memories': [{'id': 'third-memory', 'text': 'Third topic only.'}]}
    assert bridge.automatic(client.spool, 's', 'first query', harness='pi')['pending']
    gate.set()
    client.children[0].wait(timeout=2)
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .5)
    for query, identifier in [('second query', 'second-memory'), ('third query', 'third-memory')]:
        offered = bridge.automatic(client.spool, 's', query, harness='pi')
        assert offered['query'] == query and offered['shown'] == [identifier]
        assert '[memory:old-lesson]' not in offered['context']
        assert len(offered['context'].encode()) <= bridge.CONTEXT_BYTES
    assert client.calls == ['first query', 'second query', 'third query']
    assert not receipts(client.spool)  # The superseded old offer was never emitted.


def test_latest_demand_replaces_intermediate_without_parallel_http_or_stale_anchor(client, monkeypatch):
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .05)
    gate = threading.Event()
    client.gates.append(gate)
    client.routes['A'] = gate, {'memories': [{'id': 'old', 'text': 'Old topic.'}]}
    assert bridge.automatic(client.spool, 's', 'A')['pending']
    wait_for(lambda: client.calls == ['A'])
    assert bridge.automatic(client.spool, 's', 'B')['pending']
    assert bridge.automatic(client.spool, 's', 'C')['pending']
    assert len(client.children) == 1
    gate.set()
    client.children[0].wait(timeout=2)
    state = bridge.recall_state(client.spool, 's')
    assert state['ready']['query'] == state['anchor'] == 'C'
    assert client.calls == ['A', 'C'] and client.maximum == 1
    assert client.spool.db.execute("SELECT query FROM recall_cache WHERE conversation='s'").fetchone()[0] == ''


def test_stale_owner_cannot_publish_after_replacement(client, monkeypatch):
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .05)
    gate = threading.Event()
    client.gates.append(gate)
    client.routes['A'] = gate, {'memories': [{'id': 'old', 'text': 'Old result.'}]}
    bridge.automatic(client.spool, 's', 'A')
    wait_for(lambda: bool(client.calls))
    state = bridge.recall_state(client.spool, 's')
    state.update(owner='replacement', anchor='new human query')
    bridge.save_recall_state(client.spool, 's', state)
    client.spool.commit()
    gate.set()
    client.children[0].wait(timeout=2)
    assert bridge.recall_state(client.spool, 's') == state
    assert 'ready' not in state


def test_dead_worker_and_expired_offer_recover_without_exposure_or_cross_conversation(client, monkeypatch):
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .01)
    monkeypatch.setattr(bridge, 'RECALL_LIFETIME', .03)
    monkeypatch.setattr(bridge, 'kick_recall', lambda *_args: None)
    assert bridge.automatic(client.spool, 's', 'A')['pending']
    owner = bridge.recall_state(client.spool, 's')['owner']
    time.sleep(.04)
    assert bridge.automatic(client.spool, 's', 'B')['error'] == 'recall_unavailable'
    state = bridge.recall_state(client.spool, 's')
    assert state['owner'] != owner and state['anchor'] == 'B'
    state.update(owner=None, ready=dict(query='A', token='expired', fetched=time.time() - 301,
                                       items=[], revision=None))
    bridge.save_recall_state(client.spool, 's', state)
    client.spool.commit()
    assert bridge.automatic(client.spool, 's', 'B')['pending']
    assert 'ready' not in bridge.recall_state(client.spool, 's')
    assert bridge.automatic(client.spool, 'other', '[HERDR AGENT MESSAGE] unrelated') == {'context': '', 'shown': []}
    assert not receipts(client.spool) and client.calls == []


def test_first_deferred_request_retains_fresh_legacy_followup_anchor(client, monkeypatch):
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .01)
    monkeypatch.setattr(bridge, 'kick_recall', lambda *_args: None)
    client.spool.db.execute('INSERT INTO recall_cache(conversation,query,context,shown,updated) VALUES(?,?,?,?,?)',
                            ('s', 'Original human topic.', 'Cached offer.', '[]', time.time()))
    assert bridge.automatic(client.spool, 's', 'And for tomorrow?')['pending']
    state = bridge.recall_state(client.spool, 's')
    assert state['latest']['previous'] == 'Original human topic.'
    assert state['anchor'] == 'And for tomorrow?'
    assert client.calls == []


def test_worker_has_finite_lifetime_and_terminal_failure_differs_from_healthy_empty(client, monkeypatch):
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .05)
    monkeypatch.setattr(bridge, 'RECALL_LIFETIME', .3)
    gate = threading.Event()
    client.gates.append(gate)
    client.routes['stalled'] = gate, {'memories': []}
    empty_gate = threading.Event()
    client.gates.append(empty_gate)
    client.routes['empty'] = empty_gate, {'memories': []}
    assert bridge.automatic(client.spool, 's', 'stalled')['pending']
    client.children[0].wait(timeout=2)
    assert bridge.automatic(client.spool, 's', 'empty')['error'] == 'recall_unavailable'
    empty_gate.set()
    client.children[-1].wait(timeout=2)
    assert bridge.automatic(client.spool, 's', 'empty') == {'context': '', 'shown': [], 'query': 'empty'}
    client.routes['bad'] = None, {'status': 'error'}
    monkeypatch.setattr(bridge, 'RECALL_WAIT', 1)
    failed = bridge.automatic(client.spool, 's', 'bad')
    assert failed['error'] == 'recall_unavailable' and 'pending' not in failed


def test_foreground_process_group_cancellation_leaves_owned_worker_to_finish(client, tmp_path):
    gate = threading.Event()
    client.gates.append(gate)
    client.routes['owned cancellation query'] = gate, {'memories': [{'id': 'kept', 'text': 'Owned result.'}]}
    pidfile = tmp_path / 'worker.pid'
    script = '''from memento import bridge
import pathlib
original=bridge.kick_recall
def launch(*args):
 child=original(*args)
 pathlib.Path(PIDFILE).write_text(str(child.pid))
 return child
bridge.kick_recall=launch
raise SystemExit(bridge.main(['native','--config',CONFIG]))
'''.replace('PIDFILE', repr(str(pidfile))).replace('CONFIG', repr(client.spool.config_path))
    environment = dict(os.environ)
    environment.pop('MEMENTO_PROCESSING', None)
    parent = subprocess.Popen([sys.executable, '-c', script], stdin=subprocess.PIPE,
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True, env=environment)
    worker = None
    try:
        parent.stdin.write(bridge.encode(dict(harness='pi', session_id='cancel', action='recall', query='owned cancellation query')))
        parent.stdin.close()
        wait_for(lambda: pidfile.exists() and bool(client.calls))
        worker = int(pidfile.read_text())
        assert os.getpgid(worker) != parent.pid
        os.killpg(parent.pid, signal.SIGTERM)
        parent.wait(timeout=2)
        gate.set()
        wait_for(lambda: 'ready' in bridge.recall_state(client.spool, 'cancel'))
        assert bridge.recall_state(client.spool, 'cancel')['ready']['query'] == 'owned cancellation query'
        assert client.calls == ['owned cancellation query'] and not receipts(client.spool)
    finally:
        if parent.poll() is None:
            os.killpg(parent.pid, signal.SIGTERM)
            parent.wait(timeout=2)
        if worker and bridge.recall_state(client.spool, 'cancel').get('owner'):
            os.kill(worker, signal.SIGTERM)


def test_ready_claim_is_turn_bound_reserved_for_foreground_and_consumed_once(client, monkeypatch):
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .01)
    gate = threading.Event()
    client.gates.append(gate)
    client.routes['same query'] = gate, {'memories': [{'id': 'late', 'text': 'Late synthetic memory.'}]}
    pending = bridge.automatic(client.spool, 's', 'same query', turn='first')
    gate.set()
    client.children[0].wait(timeout=2)
    state = bridge.recall_state(client.spool, 's')
    state.update(foreground='sync-owner', foreground_until=time.time() + 5)
    bridge.save_recall_state(client.spool, 's', state)
    client.spool.commit()
    assert bridge.recall_ready(client.spool, 's', 'first', token=pending['recall_token']) == {'pending': True}
    state.pop('foreground')
    state['turn'] = 'second'  # An identical new prompt is still a different turn.
    bridge.save_recall_state(client.spool, 's', state)
    client.spool.commit()
    assert bridge.recall_ready(client.spool, 's', 'first', token=pending['recall_token']) == {'pending': False}
    assert 'ready' in bridge.recall_state(client.spool, 's')
    offered = bridge.recall_ready(client.spool, 's', 'second', token=pending['recall_token'])
    assert offered['shown'] == ['late'] and offered['query'] == 'same query'
    assert bridge.recall_ready(client.spool, 's', 'second', token=pending['recall_token']) == {'pending': False}
    assert client.calls == ['same query']


def test_expired_claim_rolls_back_ready_cache_notice_and_exposure_then_delivers(client, monkeypatch):
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .01)
    monkeypatch.setattr(bridge, 'CLIENT_REVISION', 'a' * 64)
    gate = threading.Event()
    client.gates.append(gate)
    client.routes['slow claim'] = gate, {'memories': [dict(id='claim-lesson', version=4,
        category='behavioral_suggestion', behavior=dict(applicability='For this synthetic request.',
            conduct='Use the supported path.', exceptions=['Retain human consent.']))], 'client_revision': 'b' * 64}
    pending = bridge.automatic(client.spool, 'claim', 'slow claim', turn='owned-turn', harness='pi')
    gate.set()
    client.children[0].wait(timeout=2)
    ready = bridge.recall_state(client.spool, 'claim')
    options = dict(token=pending['recall_token'], harness='pi')
    assert bridge.recall_ready(client.spool, 'claim', 'owned-turn', claim_before=time.time() - 1, **options) == {'pending': True}
    clock = [time.time()]
    monkeypatch.setattr(bridge.time, 'time', lambda: clock[0])
    original = bridge.recall_offer
    def slow_offer(*args, **kwargs):
        offered = original(*args, **kwargs)
        clock[0] += .03  # Deterministically expire after writes, before commit.
        return offered
    monkeypatch.setattr(bridge, 'recall_offer', slow_offer)
    assert bridge.recall_ready(client.spool, 'claim', 'owned-turn', claim_before=time.time() + .01, **options) == {'pending': True}
    assert bridge.recall_state(client.spool, 'claim') == ready
    assert client.spool.db.execute("SELECT query,context,shown,updated FROM recall_cache WHERE conversation='claim'").fetchone() == ('', '', '[]', 0)
    assert not receipts(client.spool) and not client.spool.db.in_transaction
    assert not client.spool.db.execute('SELECT 1 FROM recall_cache WHERE conversation=?', (bridge._UPDATE_NOTICE_KEY,)).fetchone()
    monkeypatch.setattr(bridge, 'recall_offer', original)
    offered = bridge.recall_ready(client.spool, 'claim', 'owned-turn', claim_before=time.time() + .2, **options)
    assert offered['shown'] == ['claim-lesson'] and offered['query'] == 'slow claim'
    assert offered['update_notice'] and len(receipts(client.spool)) == 1
    assert bridge.recall_ready(client.spool, 'claim', 'owned-turn', claim_before=time.time() + .2, **options) == {'pending': False}
    assert client.calls == ['slow claim']


def test_codex_async_can_start_before_sync_and_never_starts_another_request(client, monkeypatch):
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .1)
    monkeypatch.setattr(bridge, 'RECALL_LIFETIME', 2)
    gate = threading.Event()
    client.gates.append(gate)
    client.routes['codex topic'] = gate, {'memories': [{'id': 'codex-late', 'text': 'Synthetic late memory. ' * 20}]}
    data = dict(session_id='codex-session', turn_id='native-turn', hook_event_name='UserPromptSubmit', prompt='codex topic')
    def async_hook():
        spool = bridge.Spool(client.spool.config_path, client.spool.config)
        try:
            return bridge.codex_late(spool, data)
        finally:
            spool.close()
    with ThreadPoolExecutor(max_workers=1) as executor:
        late = executor.submit(async_hook)
        sync = bridge.hook(client.spool, 'codex', data)
        assert 'codex-late' not in sync['hookSpecificOutput']['additionalContext']
        gate.set()
        output = late.result(timeout=3)
    assert '[memory:codex-late]' in output['hookSpecificOutput']['additionalContext']
    assert len((sync['hookSpecificOutput']['additionalContext'] + '\n' +
                output['hookSpecificOutput']['additionalContext']).encode()) <= bridge.CONTEXT_BYTES
    assert client.calls == ['codex topic']
    assert bridge.codex_late(client.spool, data) == {}
    assert bridge.codex_late(client.spool, {**data, 'turn_id': ''}) == {}
    assert bridge.codex_late(client.spool, {key: value for key, value in data.items() if key != 'turn_id'}) == {}


def test_codex_new_turn_fences_async_delivery_even_for_identical_prompts(client, monkeypatch):
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .05)
    gate, attached = threading.Event(), threading.Event()
    client.gates.append(gate)
    client.routes['repeated prompt'] = gate, {'memories': [{'id': 'current-only', 'text': 'Synthetic result.'}]}
    data = dict(session_id='repeated-session', hook_event_name='UserPromptSubmit', prompt='repeated prompt')
    bridge.hook(client.spool, 'codex', dict(data, turn_id='A'))
    original = bridge.recall_ready
    def observed(spool, conversation, turn, **options):
        if turn == 'codex:A':
            attached.set()
        return original(spool, conversation, turn, **options)
    monkeypatch.setattr(bridge, 'recall_ready', observed)
    def old_async():
        spool = bridge.Spool(client.spool.config_path, client.spool.config)
        try:
            return bridge.codex_late(spool, dict(data, turn_id='A'))
        finally:
            spool.close()
    with ThreadPoolExecutor(max_workers=1) as executor:
        old = executor.submit(old_async)
        assert attached.wait(2)
        bridge.hook(client.spool, 'codex', dict(data, turn_id='B'))
        assert old.result(timeout=2) == {}
    gate.set()
    client.children[0].wait(timeout=2)
    assert '[memory:current-only]' in bridge.codex_late(client.spool, dict(data, turn_id='B'))['hookSpecificOutput']['additionalContext']
    assert client.calls == ['repeated prompt']


def test_codex_full_sync_budget_preserves_ready_behavior_for_next_human_turn(client, monkeypatch):
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .01)
    gate = threading.Event()
    client.gates.append(gate)
    client.routes['full budget'] = gate, {'memories': [dict(id='budget-lesson', version=3,
        category='behavioral_suggestion', behavior=dict(applicability='For this synthetic setup.',
            conduct='Use the supported path.', exceptions=['Retain human consent.']))]}
    data = dict(session_id='budget-session', turn_id='budget-turn', prompt='full budget', hook_event_name='UserPromptSubmit')
    provenance = bridge.hook(client.spool, 'codex', dict(data, hook_event_name='SessionStart'))['hookSpecificOutput']['additionalContext']
    available = bridge.CONTEXT_BYTES - len((provenance + '\n').encode())
    client.spool.db.execute('INSERT INTO recall_cache(conversation,query,context,shown,updated) VALUES(?,?,?,?,?)',
                           ('budget-session', 'full budget', 'x' * available, '[]', time.time()))
    sync = bridge.hook(client.spool, 'codex', data)
    assert len(sync['hookSpecificOutput']['additionalContext'].encode()) == bridge.CONTEXT_BYTES
    assert bridge.recall_state(client.spool, 'budget-session')['late_budget'] == 0
    gate.set()
    client.children[0].wait(timeout=2)
    ready = bridge.recall_state(client.spool, 'budget-session')['ready']
    assert bridge.codex_late(client.spool, data) == {}
    assert bridge.recall_state(client.spool, 'budget-session')['ready'] == ready
    assert not receipts(client.spool)
    next_turn = bridge.hook(client.spool, 'codex', dict(data, prompt='next topic', turn_id='next-turn'))
    assert '[memory:budget-lesson]' in next_turn['hookSpecificOutput']['additionalContext']
    assert len(receipts(client.spool)) == 1


def test_codex_foreground_release_between_snapshot_and_claim_never_consumes_zero_budget(client, monkeypatch):
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .01)
    gate = threading.Event()
    client.gates.append(gate)
    client.routes['release race'] = gate, {'memories': [{'id': 'race-memory', 'text': 'Synthetic memory.'}]}
    bridge.automatic(client.spool, 'race', 'release race', turn='codex:race-turn')
    gate.set()
    client.children[0].wait(timeout=2)
    state = bridge.recall_state(client.spool, 'race')
    state.update(foreground='reserved', foreground_until=time.time() + 5, late_budget=0)
    bridge.save_recall_state(client.spool, 'race', state)
    client.spool.commit()
    original_state, original_ready = bridge.recall_state, bridge.recall_ready
    budgets = []
    released = False
    def snapshot(spool, conversation):
        nonlocal released
        sampled = original_state(spool, conversation)
        if not released:
            released = True
            fresh = dict(sampled, late_budget=bridge.CONTEXT_BYTES)
            fresh.pop('foreground')
            bridge.save_recall_state(spool, conversation, fresh)
            spool.commit()
        return sampled  # Foreground releases after the reader took its snapshot.
    def claimed(*args, **options):
        budgets.append(options['budget'])
        return original_ready(*args, **options)
    monkeypatch.setattr(bridge, 'recall_state', snapshot)
    monkeypatch.setattr(bridge, 'recall_ready', claimed)
    output = bridge.codex_late(client.spool, dict(session_id='race', turn_id='race-turn', hook_event_name='UserPromptSubmit'))
    assert '[memory:race-memory]' in output['hookSpecificOutput']['additionalContext']
    assert budgets == [bridge.CONTEXT_BYTES] and client.calls == ['release race']


@pytest.mark.parametrize('harness', ['pi', 'omp'])
def test_real_extension_context_claims_ready_same_turn_without_http_or_next_turn_duplicate(client, tmp_path, harness):
    node = shutil.which('node')
    if not node or int(subprocess.check_output([node, '--version'], text=True).lstrip('v').split('.')[0]) < 23:
        pytest.skip('Requires Node >=23 TypeScript stripping')
    gate = threading.Event()
    client.gates.append(gate)
    client.routes['native topic'] = gate, {'memories': [{'id': 'boundary-memory', 'text': 'Synthetic same-turn fact.'}]}
    source = Path(bridge.__file__).with_name('native_shared.ts')
    observer = tmp_path / 'boundary.mjs'
    observer.write_text('import {installNative} from ' + json.dumps(source.as_uri()) + ';\n' + '''
import {createInterface} from 'node:readline';
const input=createInterface({input:process.stdin})[Symbol.asyncIterator]();
const handlers=new Map();
const api={on:(name,fn)=>handlers.set(name,fn),registerFlag:()=>{},getFlag:()=>process.env.MEMENTO_CONFIG,registerTool:()=>{}};
const Type=new Proxy({},{get:()=>()=>({})});
installNative(api,Type,process.env.TEST_HARNESS);
const ctx={cwd:process.cwd(),sessionManager:{getSessionId:()=>"native-boundary",getSessionFile:()=>undefined,getEntries:()=>[]}};
await handlers.get("session_start")({},ctx);
await handlers.get("before_agent_start")({prompt:"native topic",messages:[]},ctx);
await handlers.get("session_compact")({},ctx);
console.log(JSON.stringify({pending:!(await handlers.get("context")({messages:[]},ctx))}));
await input.next();
const first=await handlers.get("context")({messages:[]},ctx);
console.log(JSON.stringify({first:first??null}));
await input.next();
const late=first??await handlers.get("context")({messages:[]},ctx);
const replay=await handlers.get("context")({messages:[]},ctx);
console.log(JSON.stringify({late:late??null,replay:replay??null}));
await input.next();
await handlers.get("before_agent_start")({prompt:"new topic",messages:[]},ctx);
console.log(JSON.stringify({next:await handlers.get("context")({messages:[]},ctx)??null}));
await handlers.get("session_shutdown")({},ctx);
process.stdin.destroy();
''')
    environment = {**os.environ, 'MEMENTO_CONFIG': client.spool.config_path,
        'MEMENTO_BRIDGE': str(Path(bridge.__file__).resolve()), 'MEMENTO_PYTHON': sys.executable, 'TEST_HARNESS': harness}
    environment.pop('MEMENTO_PROCESSING', None)
    process = subprocess.Popen([node, str(observer)], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.PIPE, text=True, cwd=tmp_path, env=environment)
    def line():
        with selectors.DefaultSelector() as selector:
            selector.register(process.stdout, selectors.EVENT_READ)
            assert selector.select(timeout=6), 'Native callback exceeded its test bound'
        return json.loads(process.stdout.readline())
    try:
        assert line() == {'pending': True}
        gate.set()
        wait_for(lambda: 'ready' in bridge.recall_state(client.spool, 'native-boundary'))
        process.stdin.write('continue\n')
        process.stdin.flush()
        first = line()['first']
        if first is None:
            assert 'ready' in bridge.recall_state(client.spool, 'native-boundary'), 'Undelivered claim consumed its ready result'
        process.stdin.write('next model request\n')
        process.stdin.flush()
        offered = line()
        assert offered['late'] is not None
        assert offered['late'] == offered['replay']
        context = offered['late']['messages'][-1]['content'][0]['text']
        assert '[memory:boundary-memory]' in context and len(context.encode()) <= bridge.CONTEXT_BYTES
        assert 'ready' not in bridge.recall_state(client.spool, 'native-boundary')
        assert client.calls == ['native topic']  # Both context callbacks are local only.
        process.stdin.write('next human\n')
        process.stdin.flush()
        assert line() == {'next': None}
        process.communicate(timeout=3)
        assert process.returncode == 0
        assert client.calls == ['native topic', 'new topic']
    finally:
        if process.poll() is None:
            process.terminate()
            process.communicate(timeout=3)


@pytest.mark.parametrize('harness', ['pi', 'omp'])
def test_real_extension_warns_only_for_states_whose_notice_is_not_in_delivered_context(client, tmp_path, harness):
    # Debate 2 item 1: a routine early offer whose `semantic_pending` notice is in the
    # delivered context prints no stderr warning; reduced coverage never warns (owner
    # decision A3); a real incomplete result still warns, also when its notice is shown;
    # a full request that fails after the early offer still warns (unavailable + partial).
    node = shutil.which('node')
    if not node or int(subprocess.check_output([node, '--version'], text=True).lstrip('v').split('.')[0]) < 23:
        pytest.skip('Requires Node >=23 TypeScript stripping')
    fact = dict(id='anchor', version=1, category='entity_context', text='Odile Brack [person; personal] No recorded connections.')
    gates = {name: threading.Event() for name in ('long paste', 'failing paste')}
    client.gates.extend(gates.values())
    client.routes[('long paste', 'early')] = None, early_reply(ORLA)
    client.routes['long paste'] = gates['long paste'], {'memories': [ORLA, INVOICE]}
    client.routes['covered topic'] = None, {'memories': [fact], 'recall_status': 'complete',
        'recall_coverage': {'name_index': 'building', 'lexical_scan_capped': 2}}
    client.routes['partial topic'] = None, {'memories': [fact], 'recall_status': 'archive_incomplete'}
    client.routes[('failing paste', 'early')] = None, early_reply(ORLA)
    client.routes['failing paste'] = gates['failing paste'], {'error': 'synthetic failure'}
    prompts = ['long paste', 'covered topic', 'partial topic', 'failing paste']
    source = Path(bridge.__file__).with_name('native_shared.ts')
    observer = tmp_path / 'warnings.mjs'
    observer.write_text('import {installNative} from ' + json.dumps(source.as_uri()) + ';\n' + '''
import {createInterface} from 'node:readline';
const input=createInterface({input:process.stdin})[Symbol.asyncIterator]();
const handlers=new Map();
const api={on:(name,fn)=>handlers.set(name,fn),registerFlag:()=>{},getFlag:()=>process.env.MEMENTO_CONFIG,registerTool:()=>{}};
const Type=new Proxy({},{get:()=>()=>({})});
installNative(api,Type,process.env.TEST_HARNESS);
const ctx={cwd:process.cwd(),sessionManager:{getSessionId:()=>"native-warnings",getSessionFile:()=>undefined,getEntries:()=>[]}};
const text=(result)=>result?.messages?.at(-1)?.content?.[0]?.text??"";
await handlers.get("session_start")({},ctx);
for (const prompt of JSON.parse(process.env.TEST_PROMPTS)) {
  console.error(`<<${prompt}>>`);
  await handlers.get("before_agent_start")({prompt,messages:[]},ctx);
  console.log(JSON.stringify({prompt,context:text(await handlers.get("context")({messages:[]},ctx))}));
  await input.next();
  console.error(`<<${prompt} late>>`);
  console.log(JSON.stringify({prompt,late:text(await handlers.get("context")({messages:[]},ctx))}));
  await input.next();
}
await handlers.get("session_shutdown")({},ctx);
process.stdin.destroy();
''')
    environment = {**os.environ, 'MEMENTO_CONFIG': client.spool.config_path, 'TEST_PROMPTS': json.dumps(prompts),
        'MEMENTO_BRIDGE': str(Path(bridge.__file__).resolve()), 'MEMENTO_PYTHON': sys.executable, 'TEST_HARNESS': harness}
    environment.pop('MEMENTO_PROCESSING', None)
    process = subprocess.Popen([node, str(observer)], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.PIPE, text=True, cwd=tmp_path, env=environment)
    def line():
        with selectors.DefaultSelector() as selector:
            selector.register(process.stdout, selectors.EVENT_READ)
            assert selector.select(timeout=8), 'Native callback exceeded its test bound'
        return json.loads(process.stdout.readline())
    shown = {}
    try:
        for prompt in prompts:
            shown[prompt] = line()['context']
            if prompt in gates:
                gates[prompt].set()  # The full request ends; the next context callback claims it.
                wait_for(lambda: 'ready' in bridge.recall_state(client.spool, 'native-warnings'))
            process.stdin.write('next\n')
            process.stdin.flush()
            shown[prompt + ' late'] = line()['late']
            process.stdin.write('next\n')
            process.stdin.flush()
        _, stderr = process.communicate(timeout=5)
        assert process.returncode == 0, stderr
    finally:
        if process.poll() is None:
            process.terminate()
            process.communicate(timeout=3)
    warnings = dict(zip(*[iter(re.split(r'<<(.+?)>>\n?', stderr)[1:])] * 2))
    assert 'Recall partial (semantic_pending)' in shown['long paste'] and '[memory:orla]' in shown['long paste']
    assert '[memory:invoice]' in shown['long paste late'], shown
    assert not warnings['long paste'] and not warnings['long paste late'], warnings
    assert '[memory:anchor]' in shown['covered topic'] and not warnings['covered topic'], warnings
    assert 'Recall incomplete (archive_incomplete)' in shown['partial topic']
    assert 'Memento recall incomplete (archive_incomplete)' in warnings['partial topic'], warnings
    # The early offer itself stays quiet; the failed full request warns on both surfaces.
    assert '[memory:orla]' in shown['failing paste'] and not warnings['failing paste'], warnings
    assert 'not refreshed' in shown['failing paste late'], shown
    assert 'passive recall is unavailable' in warnings['failing paste late'].lower(), warnings
    assert 'Memento recall incomplete (semantic_pending)' in warnings['failing paste late'], warnings


def test_index_behind_result_is_delivered_as_partial(client, monkeypatch):
    # OD2: with the semantic index lagging, the service returns indexed + live keyword/name rows
    # labelled `index_behind`; the agent always sees the partial notice, also with no item.
    monkeypatch.setattr(bridge, 'RECALL_WAIT', 2)
    fact = dict(id='anchor', version=1, category='entity_context', text='Orla Venn [person; personal] No recorded connections.')
    client.routes['what about Orla Venn'] = None, {
        'memories': [fact], 'recall_status': 'index_behind', 'recall_failure': 'index_lag'}
    partial = bridge.automatic(client.spool, 's', 'what about Orla Venn', harness='pi')
    assert 'Recall incomplete (index_behind)' in partial['context']
    assert 'Orla Venn' in partial['context'] and partial['shown'] == ['anchor']
    client.routes['nothing indexed'] = None, {'memories': [], 'recall_status': 'index_behind', 'recall_failure': 'index_lag'}
    empty = bridge.automatic(client.spool, 's2', 'nothing indexed', harness='pi')
    assert 'Recall incomplete (index_behind)' in empty['context'] and empty['shown'] == []


def test_incomplete_service_result_is_delivered_as_partial_never_complete_or_healthy_empty(client, monkeypatch):
    # J4: the service keeps Hot context when its archive cut fails and marks it partial.
    monkeypatch.setattr(bridge, 'RECALL_WAIT', 2)
    fact = dict(id='anchor', version=1, category='entity_context', text='Odile Brack [person; personal] No recorded connections.')
    client.routes['has Odile Brack written'] = None, {
        'memories': [fact], 'recall_status': 'archive_incomplete', 'recall_failure': 'index_unavailable'}
    partial = bridge.automatic(client.spool, 's', 'has Odile Brack written', harness='pi')
    assert 'Recall incomplete (archive_incomplete)' in partial['context']
    assert 'Odile Brack' in partial['context'] and partial['shown'] == ['anchor']
    # With nothing renderable the partial notice still reaches the agent: not healthy-empty.
    client.routes['nothing fits'] = None, {'memories': [], 'recall_status': 'archive_incomplete'}
    empty = bridge.automatic(client.spool, 's2', 'nothing fits', harness='pi')
    assert 'Recall incomplete (archive_incomplete)' in empty['context'] and empty['shown'] == []
    # A complete result renders exactly as before, with no partial marker.
    client.routes['complete one'] = None, {'memories': [fact], 'recall_status': 'complete'}
    complete = bridge.automatic(client.spool, 's3', 'complete one', harness='pi')
    assert 'Recall incomplete' not in complete['context'] and complete['shown'] == ['anchor']


def test_reduced_coverage_travels_as_metadata_never_as_context_or_incomplete(client, monkeypatch):
    # recheck2-B #8: a complete result whose search coverage was reduced (name index still
    # building, lexical scan capped) keeps its status and context bytes; the adapters get
    # the coverage as metadata to warn about.
    monkeypatch.setattr(bridge, 'RECALL_WAIT', 2)
    fact = dict(id='anchor', version=1, category='entity_context', text='Odile Brack [person; personal] No recorded connections.')
    client.routes['coverage plain'] = None, {'memories': [fact], 'recall_status': 'complete'}
    client.routes['coverage reduced'] = None, {'memories': [fact], 'recall_status': 'complete',
        'recall_coverage': {'name_index': 'building', 'lexical_scan_capped': 1}}
    plain = bridge.automatic(client.spool, 'cv1', 'coverage plain', harness='pi')
    reduced = bridge.automatic(client.spool, 'cv2', 'coverage reduced', harness='pi')
    assert reduced['context'] == plain['context'].replace('coverage plain', 'coverage reduced'), (plain, reduced)
    assert reduced['shown'] == plain['shown'] == ['anchor']
    assert 'incomplete' not in reduced and 'coverage' not in plain
    assert reduced['coverage'] == 'lexical_scan_capped=1, name_index=building'


@pytest.mark.parametrize('budget', [400, 10])
def test_codex_late_reduced_coverage_stays_metadata_without_a_warning(client, monkeypatch, capsys, budget):
    # Owner decision A3 (debate 2 item 1): coverage stays in HTTP/timing metadata only.
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .01)
    gate = threading.Event()
    client.gates.append(gate)
    fact = dict(id='late-anchor', version=1, category='entity_context', text='Odile Brack [person; personal] No recorded connections.')
    client.routes['late coverage'] = gate, {'memories': [fact], 'recall_status': 'complete',
        'recall_coverage': {'name_index': 'building'}}
    bridge.automatic(client.spool, 'lc', 'late coverage', turn='codex:lc-turn')
    gate.set()
    client.children[0].wait(timeout=2)
    state = bridge.recall_state(client.spool, 'lc')
    state.pop('foreground', None)
    state['late_budget'] = budget
    bridge.save_recall_state(client.spool, 'lc', state)
    client.spool.commit()
    capsys.readouterr()
    output = bridge.codex_late(client.spool, dict(session_id='lc', turn_id='lc-turn', hook_event_name='UserPromptSubmit'))
    context = output.get('hookSpecificOutput', {}).get('additionalContext', '')
    warned = capsys.readouterr().err
    assert 'coverage reduced' not in warned.lower() and 'recall incomplete' not in warned.lower(), (output, warned)
    assert 'coverage reduced' not in context.lower() and 'incomplete' not in context.lower()
    assert budget < 100 or '[memory:late-anchor]' in context


def test_partial_notice_respects_budget_and_partial_state_travels_separately(client, monkeypatch):
    # Review-B #7: the incomplete notice never exceeds the context budget; when it cannot
    # fit, the partial state is carried as its own key, never as silent healthy-empty.
    monkeypatch.setattr(bridge, 'RECALL_WAIT', 2)
    fact = dict(id='anchor', version=1, category='entity_context', text='Odile Brack [person; personal] No recorded connections.')
    client.routes['tiny budget'] = None, {'memories': [fact], 'recall_status': 'archive_incomplete'}
    tiny = bridge.automatic(client.spool, 's5', 'tiny budget', harness='pi', budget=40)
    assert len(tiny['context'].encode('utf-8')) <= 40, tiny
    assert tiny.get('incomplete') == 'archive_incomplete', tiny
    # A budget that fits the notice keeps it in context and still reports the state.
    client.routes['roomy budget'] = None, {'memories': [fact], 'recall_status': 'archive_incomplete'}
    roomy = bridge.automatic(client.spool, 's6', 'roomy budget', harness='pi')
    assert 'Recall incomplete (archive_incomplete)' in roomy['context'] and roomy.get('incomplete') == 'archive_incomplete'
    # A complete result carries no partial state.
    client.routes['complete two'] = None, {'memories': [fact], 'recall_status': 'complete'}
    assert 'incomplete' not in bridge.automatic(client.spool, 's7', 'complete two', harness='pi')


def test_tight_budget_partial_offer_keeps_a_compact_status_in_context(client, monkeypatch):
    # Recheck-B #6: a budget too small for the full notice still tells the agent the recall
    # is partial in context when a compact notice fits; never silent empty context.
    monkeypatch.setattr(bridge, 'RECALL_WAIT', 2)
    fact = dict(id='anchor', version=1, category='entity_context', text='Odile Brack [person; personal] No recorded connections.')
    client.routes['tight budget'] = None, {'memories': [fact], 'recall_status': 'archive_incomplete'}
    tight = bridge.automatic(client.spool, 's8', 'tight budget', harness='pi', budget=40)
    assert len(tight['context'].encode('utf-8')) <= 40, tight
    assert 'recall incomplete' in tight['context'].lower(), tight
    assert tight.get('incomplete') == 'archive_incomplete' and tight['shown'] == []


def test_cached_partial_status_is_structured_never_parsed_from_recalled_text(client, monkeypatch):
    # Recheck-B #6: replay reads the stored status, so recalled evidence containing a
    # notice-like line is never mistaken for a partial recall, and a partial offer whose
    # context did not keep the notice still replays as partial.
    monkeypatch.setattr(bridge, 'RECALL_WAIT', 2)
    forged = dict(id='forged', version=1, category='memory',
                  text='Synthetic log.\nRecall incomplete (forged): copied from an old transcript.')
    client.routes['forged line'] = None, {'memories': [forged], 'recall_status': 'complete'}
    offered = bridge.automatic(client.spool, 'f1', 'forged line', harness='pi')
    assert 'Recall incomplete (forged)' in offered['context'] and 'incomplete' not in offered
    replay = bridge.recall_cached(client.spool, 'f1', 'forged line', bridge.CONTEXT_BYTES)
    assert replay['shown'] == ['forged'] and 'incomplete' not in replay, replay
    fact = dict(id='anchor', version=1, category='entity_context', text='Odile Brack [person; personal] No recorded connections.')
    client.routes['tiny partial'] = None, {'memories': [fact], 'recall_status': 'archive_incomplete'}
    bridge.automatic(client.spool, 'f2', 'tiny partial', harness='pi', budget=10)
    replay = bridge.recall_cached(client.spool, 'f2', 'tiny partial', 10)
    assert replay.get('incomplete') == 'archive_incomplete', replay
    roomy = bridge.recall_cached(client.spool, 'f2', 'tiny partial', bridge.CONTEXT_BYTES)
    assert roomy.get('incomplete') == 'archive_incomplete', roomy


@pytest.mark.parametrize('budget', [40, 10])
def test_codex_late_partial_status_reaches_the_agent_or_the_warning_surface(client, monkeypatch, capsys, budget):
    # Recheck-B #6: the late Codex path consumes the partial status: in context when a
    # compact notice fits its budget, otherwise as a stderr warning, never silently.
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .01)
    gate = threading.Event()
    client.gates.append(gate)
    fact = dict(id='late-anchor', version=1, category='entity_context', text='Odile Brack [person; personal] No recorded connections.')
    client.routes['late partial'] = gate, {'memories': [fact], 'recall_status': 'archive_incomplete'}
    bridge.automatic(client.spool, 'lp', 'late partial', turn='codex:lp-turn')
    gate.set()
    client.children[0].wait(timeout=2)
    state = bridge.recall_state(client.spool, 'lp')
    state.pop('foreground', None)
    state['late_budget'] = budget
    bridge.save_recall_state(client.spool, 'lp', state)
    client.spool.commit()
    capsys.readouterr()
    output = bridge.codex_late(client.spool, dict(session_id='lp', turn_id='lp-turn', hook_event_name='UserPromptSubmit'))
    context = output.get('hookSpecificOutput', {}).get('additionalContext', '')
    warned = capsys.readouterr().err
    assert len(context.encode('utf-8')) <= budget
    assert 'recall incomplete' in context.lower() or 'recall incomplete' in warned.lower(), (output, warned)


ORLA = {'id': 'orla', 'version': 1, 'category': 'entity_context',
        'text': 'Orla Venn [person; personal] Connections: related_to Orla Venn runs the kiln rota.'}
INVOICE = {'id': 'invoice', 'version': 1, 'text': 'The greenhouse sensor invoice is paid from the facilities budget.'}


def early_reply(*rows):
    return {'memories': list(rows), 'recall_status': 'semantic_pending', 'recall_failure': 'pending',
            'recall_stage': 'early'}


def test_early_connected_offer_arrives_inside_the_wait_and_the_full_result_adds_only_new_rows_late(client):
    gate = threading.Event()
    client.gates.append(gate)
    client.routes[('long paste', 'early')] = None, early_reply(ORLA)
    client.routes['long paste'] = gate, {'memories': [ORLA, INVOICE]}
    started = time.monotonic()
    offered = bridge.automatic(client.spool, 's', 'long paste', harness='pi', turn='t1')
    assert bridge.RECALL_WAIT - bridge.EARLY_MARGIN <= time.monotonic() - started < 3.5
    assert offered['pending'] and offered['incomplete'] == 'semantic_pending' and offered['shown'] == ['orla']
    assert 'Recall partial (semantic_pending)' in offered['context'] and '[memory:orla]' in offered['context']
    assert 'part of memory search failed' not in offered['context']
    # The same demand's full request is still running: nothing to claim yet, no new request.
    assert bridge.recall_ready(client.spool, 's', 't1', token=offered['recall_token'], harness='pi') == {'pending': True}
    gate.set()
    client.children[0].wait(timeout=2)
    late = bridge.recall_ready(client.spool, 's', 't1', token=offered['recall_token'], harness='pi')
    assert late['shown'] == ['invoice'] and 'incomplete' not in late
    assert 'Delayed recall for an earlier request: "long paste"' in late['context']
    assert '[memory:orla]' not in late['context']  # Already offered early, not repeated.
    assert client.calls == ['long paste', 'long paste'] and client.early_calls == ['long paste']
    assert client.maximum == 1


def test_a_fitting_prompt_answered_as_final_sends_one_request(client):
    # A prompt that fits the bounded query: the early-flagged request is answered as final
    # (no `recall_stage`), so it is the complete result and no second request follows.
    client.routes['short'] = None, {'memories': [INVOICE]}
    offered = bridge.automatic(client.spool, 's2', 'short', harness='pi')
    assert offered['shown'] == ['invoice'] and not offered.get('pending')
    assert 'Recall partial' not in offered['context'] and 'incomplete' not in offered
    client.children[-1].wait(timeout=2)
    assert client.calls == ['short'] and client.early_calls == []


def seed_early(spool, conversation, query, items, *, token='seed-token'):
    """A demand whose early pass already returned and whose full request is still running."""
    state = dict(owner='seed-owner', deadline=time.time() + 30, active_slot='human',
                 latest=dict(query=query, previous='', token=token),
                 early=dict(items=items, incomplete='semantic_pending', early=True, query=query,
                            token=token, fetched=time.time()))
    spool.db.execute('BEGIN IMMEDIATE')
    bridge.save_recall_state(spool, conversation, state)
    spool.commit()


EARLY_ITEM = dict(id='orla', prefix='[memory:orla] [fact] ', suggestion=False, media=False,
                  text=ORLA['text'], rationale='', identity_version=1, version=None)


def test_available_early_offer_is_delivered_once_at_handover(client, monkeypatch):
    # No owner is started for a demand already running.
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .6)
    monkeypatch.setattr(bridge, 'EARLY_MARGIN', .2)
    seed_early(client.spool, 's', 'long paste', [EARLY_ITEM])
    started = time.monotonic()
    offered = bridge.automatic(client.spool, 's', 'long paste', harness='pi', turn='t1')
    assert .4 <= time.monotonic() - started < .8
    assert offered['pending'] and offered['incomplete'] == 'semantic_pending' and offered['shown'] == ['orla']
    assert 'Recall partial (semantic_pending): early context only.' in offered['context']
    assert '[memory:orla]' in offered['context'] and offered['recall_token'] == 'seed-token'
    state = bridge.recall_state(client.spool, 's')
    assert 'early' not in state and state['early_shown'] == {'token': 'seed-token', 'items': [['orla', 1]]}
    assert client.calls == []
    # Delivered once: a later full result of that demand adds only rows the offer did not show.
    ready = dict(items=[EARLY_ITEM, dict(EARLY_ITEM, id='invoice', prefix='[memory:invoice] [fact] ',
                                         text=INVOICE['text'])], query='long paste', token='seed-token',
                 fetched=time.time())
    assert [item['id'] for item in bridge.after_early(state, ready)['items']] == ['invoice']


def test_full_result_ready_with_the_early_offer_is_delivered_instead_of_it(client, monkeypatch):
    # The full result of the same demand is ready when the wait looks: it supersedes the early
    # offer (complete, not partial, nothing pending).
    seed_early(client.spool, 's', 'long paste', [EARLY_ITEM])
    invoice = dict(EARLY_ITEM, id='invoice', prefix='[memory:invoice] [fact] ', text=INVOICE['text'])
    real, injected = bridge.save_recall_state, []
    def saving(spool, conversation, state):
        if not injected and state.get('latest', {}).get('token') == 'seed-token':
            injected.append(1)  # The first save of this call: the worker's result lands now.
            state = dict(state, ready=dict(items=[EARLY_ITEM, invoice], query='long paste',
                                           token='seed-token', fetched=time.time()))
        return real(spool, conversation, state)
    monkeypatch.setattr(bridge, 'save_recall_state', saving)
    offered = bridge.automatic(client.spool, 's', 'long paste', harness='pi', turn='t1')
    assert offered['shown'] == ['orla', 'invoice'] and not offered.get('pending') and 'incomplete' not in offered
    assert 'Recall partial' not in offered['context']
    assert 'early_shown' not in bridge.recall_state(client.spool, 's')


@pytest.mark.parametrize('harness,oversized', [('pi', True), ('pi', False), ('omp', False),
                                               ('claude', False), ('agy', False), ('codex', False)])
def test_full_result_keeps_its_foreground_window_when_early_cannot_help(
        client, monkeypatch, harness, oversized):
    if oversized:
        # Take the early branch on the first poll and confirm that failed packing rolls back.
        monkeypatch.setattr(bridge, 'EARLY_MARGIN', bridge.RECALL_WAIT)
    item = dict(EARLY_ITEM, text='x' * 1000) if oversized else EARLY_ITEM
    seed_early(client.spool, 's', 'long paste', [item])
    invoice = dict(EARLY_ITEM, id='invoice', prefix='[memory:invoice] [fact] ', text=INVOICE['text'])
    original_sleep = time.sleep

    def finish_full(seconds):
        state = bridge.recall_state(client.spool, 's')
        assert 'early_shown' not in state
        if 'ready' not in state:
            client.spool.db.execute('BEGIN IMMEDIATE')
            state['ready'] = dict(items=[invoice], query='long paste', token='seed-token',
                                  fetched=time.time())
            bridge.save_recall_state(client.spool, 's', state)
            client.spool.commit()
        original_sleep(seconds)

    monkeypatch.setattr(bridge.time, 'sleep', finish_full)
    offered = bridge.automatic(client.spool, 's', 'long paste', budget=500, harness=harness, turn='t1')
    assert offered['shown'] == ['invoice'] and 'incomplete' not in offered
    assert not offered.get('pending')
    assert 'early_shown' not in bridge.recall_state(client.spool, 's')


@pytest.mark.parametrize('case', ['empty', 'other_demand'])
def test_early_pass_without_items_or_for_another_demand_is_not_handed_over(client, monkeypatch, case):
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .4)
    seed_early(client.spool, 's', 'long paste', [] if case == 'empty' else [EARLY_ITEM],
               token='seed-token')
    if case == 'other_demand':
        # An early result that belongs to a replaced demand never reaches the current one.
        client.spool.db.execute('BEGIN IMMEDIATE')
        state = bridge.recall_state(client.spool, 's')
        state['early']['token'] = 'older-demand'
        bridge.save_recall_state(client.spool, 's', state)
        client.spool.commit()
    started = time.monotonic()
    offered = bridge.automatic(client.spool, 's', 'long paste', harness='pi', turn='t1')
    assert time.monotonic() - started >= .35  # Waited out the wait: nothing to hand over.
    assert offered['pending'] and not offered['context'] and 'incomplete' not in offered
    assert 'early_shown' not in bridge.recall_state(client.spool, 's')


def test_empty_early_pass_is_not_an_offer_and_a_failed_full_request_is_never_complete(client, monkeypatch):
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .4)
    gate = threading.Event()
    client.gates.append(gate)
    client.routes[('unnamed paste', 'early')] = None, early_reply()
    client.routes['unnamed paste'] = gate, {'memories': [INVOICE]}
    pending = bridge.automatic(client.spool, 's', 'unnamed paste', harness='pi', turn='t1')
    assert pending['pending'] and not pending['context'] and 'incomplete' not in pending
    gate.set()
    client.children[0].wait(timeout=2)
    late = bridge.recall_ready(client.spool, 's', 't1', token=pending['recall_token'], harness='pi')
    assert late['shown'] == ['invoice'] and 'incomplete' not in late
    # The full request fails after the early offer was delivered: reported, never complete.
    monkeypatch.setattr(bridge, 'RECALL_WAIT', 1.5)  # Room for a loaded worker start.
    failing = threading.Event()
    client.gates.append(failing)
    client.routes[('long paste', 'early')] = None, early_reply(ORLA)
    client.routes['long paste'] = failing, {'error': 'synthetic failure'}
    offered = bridge.automatic(client.spool, 's3', 'long paste', harness='pi', turn='t3')
    assert offered['incomplete'] == 'semantic_pending' and offered['shown'] == ['orla']
    failing.set()
    client.children[-1].wait(timeout=2)
    late = bridge.recall_ready(client.spool, 's3', 't3', token=offered['recall_token'], harness='pi')
    assert late['error'] == 'recall_unavailable' and late.get('warning')
    assert late.get('incomplete') == 'semantic_pending' and 'not refreshed' in late['context']


@pytest.mark.parametrize('early_outcome', ['offer', 'deadline_503'])
def test_full_request_after_the_early_pass_keeps_its_own_service_deadline(client, early_outcome):
    # Real lifetime (the worker is a separate process): the early pass takes 1 s (an offer,
    # or a 503 at its own deadline), then the full request completes 14.2 s after it starts,
    # inside its own 15 s service deadline but past 15 s from the demand. The late result
    # is delivered, not an error.
    slow = lambda seconds: SimpleNamespace(wait=lambda _timeout: time.sleep(seconds))
    client.routes[('long paste', 'early')] = slow(1.0), early_reply(ORLA) if early_outcome == 'offer' else 503
    client.routes['long paste'] = slow(14.2), {'memories': [ORLA, INVOICE]}
    started = time.monotonic()
    offered = bridge.automatic(client.spool, 's', 'long paste', harness='pi', turn='t1')
    assert offered['pending']
    if early_outcome == 'offer':
        assert offered['incomplete'] == 'semantic_pending' and offered['shown'] == ['orla']
    else:
        assert not offered.get('context') and 'incomplete' not in offered
    late = {'pending': True}
    while late.get('pending') and time.monotonic() - started < 19:
        time.sleep(.05)
        late = bridge.recall_ready(client.spool, 's', 't1', token=offered['recall_token'], harness='pi')
    assert time.monotonic() - started > 15  # Past the demand's original 15 s lifetime.
    assert 'error' not in late and 'incomplete' not in late, late
    assert late['shown'] == (['invoice'] if early_outcome == 'offer' else ['orla', 'invoice'])
    assert client.calls == ['long paste', 'long paste'] and client.maximum == 1


# A narrow given-name ask (`Who is Arlen?`): the service answers its early pass with one labelled
# first-name row. A fake service stands in for it here (no model, no native harness); the real
# detached worker, `bridge.automatic` and `bridge.recall_ready` run unchanged.
ARLEN = {'id': 'arlen', 'version': 1, 'category': 'entity_context', 'match': 'partial_entity_name',
         'text': 'First-name match "arlen" (not a stored alias or merge): Arlen Hart [person; professional] '
                 'Connections: works_in Hawthorn Weave [organization; edge z-works].'}


@pytest.mark.parametrize('ask', ['Who is Arlen?', 'Why is Arlen?'])
def test_identity_ask_early_row_is_offered_at_handover_labelled_partial_and_not_repeated(client, monkeypatch, ask):
    monkeypatch.setattr(bridge, 'RECALL_WAIT', .8)
    monkeypatch.setattr(bridge, 'EARLY_MARGIN', .2)
    gate = threading.Event()
    client.gates.append(gate)
    client.routes[(ask, 'early')] = None, early_reply(ARLEN)
    client.routes[ask] = gate, {'memories': [ARLEN, INVOICE]}
    started = time.monotonic()
    offered = bridge.automatic(client.spool, 'identity', ask, harness='pi', turn='t1')
    # The complete result was still in flight at the end of the foreground wait: the early row
    # is handed over once, labelled partial; nothing claims it is complete.
    assert .55 <= time.monotonic() - started < 1.5
    assert offered['pending'] and offered['incomplete'] == 'semantic_pending' and offered['shown'] == ['arlen']
    assert 'Recall partial (semantic_pending)' in offered['context']
    assert 'Arlen Hart [person; professional]' in offered['context'] and 'First-name match' in offered['context']
    gate.set()
    client.children[0].wait(timeout=2)
    late = bridge.recall_ready(client.spool, 'identity', 't1', token=offered['recall_token'], harness='pi')
    assert late['shown'] == ['invoice'] and 'incomplete' not in late
    assert '[memory:arlen]' not in late['context']
    assert client.calls == [ask, ask] and client.early_calls == [ask]


def test_identity_ask_full_result_that_lands_inside_the_wait_is_delivered_instead_of_the_early_row(client, monkeypatch):
    monkeypatch.setattr(bridge, 'RECALL_WAIT', 1.5)
    monkeypatch.setattr(bridge, 'EARLY_MARGIN', .25)
    # Only an explicit identity ask (`Who is ...`) has an early row: the service never offers one for a
    # bare word or a topic frame, so no fake early route exists for those.
    ask = 'Who is Arlen?'
    client.routes[(ask, 'early')] = None, early_reply(ARLEN)
    client.routes[ask] = None, {'memories': [ARLEN, INVOICE]}
    started = time.monotonic()
    offered = bridge.automatic(client.spool, 'identity-full', ask, harness='pi', turn='t1')
    assert time.monotonic() - started < 1.2  # The full result, not the handover time.
    assert offered['shown'] == ['arlen', 'invoice'] and not offered.get('pending')
    assert 'incomplete' not in offered and 'Recall partial' not in offered['context']
    assert 'early_shown' not in bridge.recall_state(client.spool, 'identity-full')
