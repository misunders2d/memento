"""Opt-in measurement (not collected by pytest): bridge time-to-first-native-offer.

A fake service answers the early and full requests after fixed, ASSUMED latencies (the
table below: 8.9 s is the owner's measured VPS median for a short automatic full request;
every other latency is a stand-in, none is a service measurement); the real detached recall worker and
`bridge.automatic` / `bridge.recall_ready` run unchanged. Prints, per case, the seconds until
`automatic` returns (first offer), what it shows, and when the late follow-up claims the
rest. Compare revisions by pointing PYTHONPATH at each one's `src` (a baseline copy:
`git archive <rev> src/memento | tar -x -C <dir>`; then PYTHONPATH=<dir>/src):

    PYTHONPATH=src python tests/measure_early_offer.py
"""
import json, os, statistics, sys, tempfile, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit
from pathlib import Path
from memento import bridge

ORLA = {'id': 'orla', 'version': 1, 'category': 'entity_context',
        'text': 'Orla Venn [person; personal] Connections: related_to Orla Venn runs the kiln rota.'}
INV = {'id': 'invoice', 'version': 1, 'text': 'The greenhouse sensor invoice is paid from the facilities budget.'}
EARLY = lambda *rows: {'memories': list(rows), 'recall_status': 'semantic_pending', 'recall_failure': 'pending', 'recall_stage': 'early'}
# case -> (early_delay, early_payload, full_delay, full_payload)
CASES = {
  'named_full_8.9s':    (.04, EARLY(ORLA), 8.9, {'memories': [ORLA, INV]}),   # 8.9 s: measured VPS median
  'named_full_12s':     (.04, EARLY(ORLA), 12., {'memories': [ORLA, INV]}),
  'noanchor_long_9s':   (1.0, EARLY(),      9., {'memories': [INV]}),         # bounded early pass finds nothing
  'noanchor_early_hit': (1.2, EARLY(INV),   9., {'memories': [INV]}),         # bounded semantic early hit (no names)
  'late_full_2.0s':     (.04, EARLY(ORLA), 2.0, {'memories': [ORLA, INV]}),   # full lands inside the wait
}
class H(BaseHTTPRequestHandler):
    def do_GET(self):
        p = parse_qs(urlsplit(self.path).query); q = p['q'][0]
        ed, ep, fd, fp = CASES[q]
        early = p.get('early') == ['true']
        time.sleep(ed if early else fd)
        raw = bridge.encode(ep if early else fp)
        self.send_response(200); self.send_header('Content-Length', str(len(raw))); self.end_headers(); self.wfile.write(raw)
    def log_message(self, *a): pass
server = ThreadingHTTPServer(('127.0.0.1', 0), H)
threading.Thread(target=server.serve_forever, daemon=True).start()
tmp = Path(tempfile.mkdtemp())
config = dict(uid=os.getuid(), client_uid='measure', preset='pi', url=f'http://127.0.0.1:{server.server_port}')
bridge.private_write(tmp / 'runner.json', bridge.encode(config))
spool = bridge.Spool(tmp / 'runner.json', config)
out = {}
for case in CASES:
    runs = []
    for i in range(3):
        conv = f'{case}-{i}'
        t0 = time.monotonic()
        offered = bridge.automatic(spool, conv, case, harness='pi', turn='t')
        first = time.monotonic() - t0
        row = dict(first_s=round(first, 3), shown=offered.get('shown', []), incomplete=offered.get('incomplete'),
                   pending=bool(offered.get('pending')), context=bool(offered.get('context')))
        # follow the late window until the full result is claimed (<= 16 s after start)
        late = None
        while time.monotonic() - t0 < 16:
            r = bridge.recall_ready(spool, conv, 't', token=offered.get('recall_token'), harness='pi')
            if not r.get('pending'):
                late = r; break
            time.sleep(.05)
        row['late_at_s'] = round(time.monotonic() - t0, 2) if late else None
        row['late_shown'] = (late or {}).get('shown')
        runs.append(row)
    out[case] = runs
    f = [r['first_s'] for r in runs]
    print(f"{case:20s} first offer median {statistics.median(f):.3f}s  runs={f}  shown={runs[0]['shown']} incomplete={runs[0]['incomplete']} late_at={[r['late_at_s'] for r in runs]} late_shown={runs[0]['late_shown']}", flush=True)
server.shutdown()
