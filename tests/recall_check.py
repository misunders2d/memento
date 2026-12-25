"""Go/no-go check of recall times on a running service (not collected by pytest).

    python3 -u tests/recall_check.py /path/to/memory.sqlite [--url http://127.0.0.1:8765]
        [--find 'WORDS=EPISODE_ID'] [--up-to SEQ]

Reads only. Asks short questions, automatic and explicit, then real long prompts, because
short questions alone hid that long prompts were slow. The prompts are messages of users and
agents from the newest records of the given store, opened read-only; none is printed. The
line "prompts up to record SEQ" names the choice: pass --up-to SEQ to ask the same again.
An automatic prompt is timed until its full result: the early request, and the full one when
the early answer is not final. The client may show an early offer sooner; that is not counted,
so a slow full search cannot hide behind it. GO: at most 5 % of the prompts of each length, or
one of them, takes over 3 seconds, every --find is among the first ten, and at most one explicit
question fails (its time is only shown). It never asks /status,
which can start a count of the whole store. Takes about two minutes.
"""
import argparse, json, sqlite3, sys, time, urllib.error, urllib.parse, urllib.request

QUESTIONS = ['why is it slow today', 'what did we decide about the backup', 'open questions for the photos',
             'how do we deploy the server', 'who owns the weekly report', 'what is the plan for next week',
             'which model should review this', 'did the upload finish', 'status of the forecast',
             'how do I restart the agent', 'what changed in the script', 'where are the design notes']
CLASSES = [(200, 400), (400, 1200), (1200, 2300), (2300, 4001)]
EACH, NEWEST, LIMIT, FAILED = 10, 100_000, 3., 99.
arguments = argparse.ArgumentParser()
arguments.add_argument('database')
arguments.add_argument('--url', default='http://127.0.0.1:8765')
arguments.add_argument('--find', action='append', default=[])
arguments.add_argument('--up-to', type=int)
options = arguments.parse_args()


def ask(query, **parameters):
    began = time.time()
    address = options.url + '/recall?' + urllib.parse.urlencode({'q': query, **parameters})
    with urllib.request.urlopen(address, timeout=35) as answer:
        body = json.load(answer)
    return body, time.time() - began


def automatic(query):
    same = {'limit': 6, 'effort': 'cheap', 'automatic': 'true'}
    began = time.time()
    try:
        final = ask(query, early='true', **same)[0].get('recall_stage') != 'early'
    except urllib.error.HTTPError as error:
        if error.code != 503:
            raise
        final = False  # The early request ran out of its time: the client asks in full.
    if not final:
        ask(query, **same)
    return time.time() - began


def measure(name, queries, run, limit=LIMIT):
    times = []
    for query in queries:
        try:
            times.append(run(query))
        except OSError as error:
            times.append(FAILED)
            print(name, 'failed:', type(error).__name__)
        time.sleep(.3)
    if not times:
        print(f'{name}: no prompt of this length found')
        return False
    times.sort()
    slow = sum(took > LIMIT for took in times)
    print(f'{name}: median {times[len(times) // 2]:.2f} s, max {times[-1]:.2f} s, over 3 s {slow} of {len(times)}')
    return sum(took > limit for took in times) <= max(1, len(times) // 20)


def prompts():
    db = sqlite3.connect(f'file:{urllib.parse.quote(options.database)}?mode=ro', uri=True, timeout=10)
    top = options.up_to or db.execute('SELECT max(seq) FROM episodes').fetchone()[0]
    print('prompts up to record', top)
    found = db.execute("SELECT text FROM episodes WHERE seq>? AND seq<=? AND kind='user' AND length(text)>=? "
                       'ORDER BY id', (top - NEWEST, top, CLASSES[0][0])).fetchall()
    # Ids are random, so their order mixes days, machines and senders.
    texts = list(dict.fromkeys(text.strip()[:4000] for text, in found))
    return [[text for text in texts if low <= len(text) < high][:EACH] for low, high in CLASSES]


good = True
for wanted in options.find:
    words, episode = wanted.rsplit('=', 1)
    body, took = ask(words, limit=10)
    places = [at for at, row in enumerate(body['memories'], 1) if row.get('episode_id') == episode]
    print(f'{words}: at place {places or "none"}, {took:.2f} s')
    good &= bool(places)
long = prompts()
good &= measure('automatic, short question', QUESTIONS, automatic)
good &= measure('explicit, short question', QUESTIONS, lambda query: ask(query, limit=10)[1], limit=FAILED - 1)
for (low, high), queries in zip(CLASSES, long):
    good &= measure(f'automatic, {low} to {high - 1} characters', queries, automatic)
print('messages still on their way:', ask(QUESTIONS[0], limit=1)[0].get('late_messages', 0))
print('GO' if good else 'NO GO')
sys.exit(not good)
