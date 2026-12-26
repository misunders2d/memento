"""Persistent launcher lifecycle tests; real native qualification is separate."""
import json
import os
from pathlib import Path
import sys
import textwrap
import time

import pytest

from memento import runner, worker


@pytest.fixture
def native(tmp_path,monkeypatch):
    trace=tmp_path/'trace.jsonl'
    script=tmp_path/'native'
    script.write_text('#!'+sys.executable+'\n'+textwrap.dedent('''
        import json,os,sys,time
        def emit(value,err=False):
            print(json.dumps(value),file=sys.stderr if err else sys.stdout,flush=True)
        if '--help' in sys.argv:
            print('--mode --no-session --no-builtin-tools --no-extensions --no-mcp --no-skills --no-prompt-templates --no-context-files --no-approve --no-themes')
            raise SystemExit
        def catalog():
            tool='memento_work'
            all=[dict(name=tool,exposure='direct',reachesTools=False)]
            if os.environ.get('EXTRA_TOOL'):all.append(dict(name='bash',exposure='direct',reachesTools=False))
            emit(dict(type='memento_worker_catalog',active=[tool],all=all),True)
        catalog()
        boundary_sent=False
        for line in sys.stdin:
            message=json.loads(line)
            with open(os.environ['WORKER_TEST_TRACE'],'a') as file:file.write(json.dumps(dict(pid=os.getpid(),type=message['type']))+'\\n')
            if message['type']=='prompt':
                if os.environ.get('FAIL_CAUSE'):
                    emit(dict(type='memento_worker_model',model='synthetic',usage={},stop_reason='error',cause=os.environ['FAIL_CAUSE']),True)
                    emit(dict(type='agent_settled',aborted=False))
                    continue
                if os.environ.get('BOUNDARY') and not boundary_sent:
                    boundary_sent=True
                    emit(dict(type='memento_worker_state',claimed=[dict(id='checkpoint',owner='lease-c',kind='consolidate')],lease_seconds=.12),True)
                    time.sleep(float(os.environ.get('SUBMIT_DELAY','0')))
                    emit(dict(type='memento_worker_state',completed='checkpoint',boundary=True,claimed=[]),True)
                    continue
                if os.environ.get('REOPEN'):
                    # Consolidation exhausted, then extraction exhausted after the adapter reopened consolidation.
                    emit(dict(type='memento_worker_state',empty=True,kind='consolidate',claimed=[],empty_kinds=['consolidate']),True)
                    emit(dict(type='memento_worker_state',empty=True,kind='extract',claimed=[],empty_kinds=['extract']),True)
                    emit(dict(type='memento_worker_state',claimed=[dict(id='late',owner='lease-l',kind='consolidate')],lease_seconds=.12,empty_kinds=['extract']),True)
                    emit(dict(type='memento_worker_state',completed='late',claimed=[],empty_kinds=['extract']),True)
                    emit(dict(type='memento_worker_state',empty=True,kind='consolidate',claimed=[],empty_kinds=['consolidate','extract']),True)
                    continue
                if os.environ.get('AUTO_RELEASE'):
                    # The adapter releases a service-rejected job itself: failed attempt, then release, no model turn.
                    emit(dict(type='memento_worker_state',claimed=[dict(id='first',owner='lease-a',kind='consolidate')],lease_seconds=.12,empty_kinds=[]),True)
                    emit(dict(type='memento_worker_model',model='synthetic',usage=dict(input=10,output=2),stop_reason='toolUse'),True)
                    emit(dict(type='memento_worker_state',error=True,code=os.environ['AUTO_RELEASE'],action='submit',http_status=422),True)
                    emit(dict(type='memento_worker_state',claimed=[],empty_kinds=[],completed=None,released='first',boundary=False,empty=False),True)
                    time.sleep(.3)  # several renewal intervals with nothing held
                    emit(dict(type='memento_worker_model',model='synthetic',usage=dict(input=3,output=1),stop_reason='toolUse'),True)
                    emit(dict(type='memento_worker_state',claimed=[dict(id='second',owner='lease-b',kind='consolidate')],lease_seconds=.12,kind='consolidate',empty_kinds=[]),True)
                    emit(dict(type='memento_worker_state',completed='second',claimed=[],empty_kinds=[]),True)
                    emit(dict(type='memento_worker_state',empty=True,kind='consolidate',claimed=[],empty_kinds=['consolidate','extract']),True)
                    continue
                if os.environ.get('FAIL_DETAIL'):
                    for code in (os.environ['FAIL_DETAIL'],'secret private evidence'):
                        emit(dict(type='memento_worker_state',error=True,code=code,action='submit',http_status=422),True)
                if os.environ.get('RETRY'):
                    emit(dict(type='memento_worker_model',model='synthetic',usage={},stop_reason='error'),True)
                    emit(dict(type='message_end',message=dict(role='assistant',stopReason='error')))
                    emit(dict(type='agent_end',willRetry=True))
                emit(dict(type='memento_worker_state',claimed=[dict(id='first',owner='lease-a',kind='consolidate')],lease_seconds=.12),True)
                if os.environ.get('HANG'):time.sleep(30)
                # Submit commits server-side, then its next claim may take longer than a renewal.
                time.sleep(float(os.environ.get('SUBMIT_DELAY','.15')))
                emit(dict(type='message_end',message=dict(role='assistant',model='synthetic',usage=dict(input=10,output=2,secret='do not print'),content='do not print')),False)
                emit(dict(type='memento_worker_model',model='synthetic',usage=dict(input=10,output=2),stop_reason='toolUse'),True)
                emit(dict(type='memento_worker_state',completed='first',claimed=[dict(id='second',owner='lease-b',kind='consolidate')],lease_seconds=.12),True)
                time.sleep(.15)
                emit(dict(type='memento_worker_state',completed='second',claimed=[]),True)
                emit(dict(type='memento_worker_state',empty=True,kind='extract',claimed=[]),True)
                emit(dict(type='memento_worker_state',empty=True,kind='consolidate',claimed=[]),True)
                emit(dict(type='agent_end'))
                emit(dict(type='agent_settled',aborted=False))
            elif message['type']=='abort':
                emit(dict(type='agent_end',willRetry=False))
                emit(dict(type='agent_settled',aborted=True))
                emit(dict(type='response',id=message['id'],command='abort',success=True))
            elif message['type']=='new_session':
                catalog()
                emit(dict(type='response',id=message['id'],command='new_session',success=True,data=dict(cancelled=False)))
    '''))
    script.chmod(0o700)
    monkeypatch.setenv('WORKER_TEST_TRACE',str(trace))
    calls=[]
    class Service:
        def __init__(self,url,timeout=15):self.base_url=url
        def post(self,path,command):
            calls.append((path,command))
            if path=='/work/pool':
                assert self.consolidation_window == ' '.join((config['timezone'],
                    config.get('consolidation_start','02:00'), config.get('consolidation_end','07:00')))
                return dict(worker_protocol=1,lease_seconds=.12,policies=dict(extract={},consolidate={}),
                            pending_extract_conversations=0,ready_candidates=2,jobs=[],pending_maintenance_groups=0,
                            eligible_extract_conversations=int(os.environ.get('ELIGIBLE','0')))
            if path=='/work/renew':
                if command['id'] in os.environ.get('RENEW_UNREACHABLE','').split(','):raise runner.RunnerError('service_unavailable')
                return {'renewed':command['id'] not in os.environ.get('RENEW_FALSE','').split(',')}
            if path=='/work' and command['action']=='status':
                return dict(id=command['command']['id'],kind='consolidate',state=os.environ.get('STATUS_STATE','done'))
            if path=='/work/release':return {'released':True}
            raise AssertionError(path)
    monkeypatch.setattr(runner,'Service',Service)
    config=dict(mode='server',preset='pi',agent='pi',command=[str(script)],timezone='UTC',
                url='http://127.0.0.1:1',deadline_seconds=3)
    return config,trace,calls


def test_two_completed_units_use_one_native_process_with_independent_renewal(native,capsys):
    config,trace,calls=native
    assert worker.tick(runner,config,consolidate_now=True)==0
    records=[json.loads(row) for row in trace.read_text().splitlines()]
    assert len({row['pid'] for row in records})==1
    assert [row['type'] for row in records]==['prompt']
    assert any(path=='/work/renew' for path,_ in calls)
    assert not any(path=='/work/release' for path,_ in calls)
    output=capsys.readouterr().out
    assert '"completed_jobs":2' in output
    assert '"model_calls":1' in output
    assert 'do not print' not in output and 'secret' not in output


def test_unexpected_native_tool_blocks_prompt_and_all_evidence(native,monkeypatch):
    config,trace,calls=native
    monkeypatch.setenv('EXTRA_TOOL','1')
    with pytest.raises(runner.RunnerError,match='tool catalog'):
        worker.tick(runner,config,consolidate_now=True)
    assert not trace.exists()
    assert [path for path,_ in calls]==['/work/pool']


def test_per_unit_timeout_kills_child_and_releases_only_unfinished_work(native,monkeypatch):
    config,trace,calls=native
    config['deadline_seconds']=.3
    monkeypatch.setenv('HANG','1')
    began=time.monotonic()
    with pytest.raises(runner.RunnerError,match='deadline'):
        worker.tick(runner,config,consolidate_now=True)
    assert time.monotonic()-began<3
    released=[command for path,command in calls if path=='/work/release']
    assert released==[dict(id='first',owner='lease-a',error='cli_failed')]
    pid=json.loads(trace.read_text().splitlines()[0])['pid']
    with pytest.raises(ProcessLookupError):os.kill(pid,0)


def test_failed_pool_reports_safe_cause_without_running_native(monkeypatch,capsys):
    class Service:
        def __init__(self,*args,**kwargs):pass
        def post(self,*args,**kwargs):
            try:raise TimeoutError('private details')
            except TimeoutError as cause:raise runner.RunnerError('service_rejected') from cause
    monkeypatch.setattr(runner,'Service',Service)
    with pytest.raises(runner.RunnerError):worker.tick(runner,dict(mode='server',url='http://127.0.0.1:1'))
    output=capsys.readouterr().out
    assert '"stage":"pool"' in output and '"cause":"timeout"' in output
    assert 'private details' not in output


def test_native_retry_is_allowed_to_settle_before_host_lifecycle_decisions(native,monkeypatch):
    config,trace,calls=native
    monkeypatch.setenv('RETRY','1')
    assert worker.tick(runner,config,consolidate_now=True)==0
    assert not any(path=='/work/release' for path,_ in calls)


def test_committed_boundary_rotates_session_in_same_native_process(native,monkeypatch):
    config,trace,calls=native
    monkeypatch.setenv('BOUNDARY','1')
    assert worker.tick(runner,config,consolidate_now=True)==0
    records=[json.loads(row) for row in trace.read_text().splitlines()]
    assert len({row['pid'] for row in records})==1
    assert [row['type'] for row in records]==['prompt','abort','new_session','prompt']


def test_rejected_submission_receipt_keeps_fixed_code_and_action_only(native,monkeypatch,capsys):
    config,trace,calls=native
    monkeypatch.setenv('FAIL_DETAIL','Loop responsibility requires exact source evidence')
    assert worker.tick(runner,config,consolidate_now=True)==1
    receipts=[json.loads(line) for line in capsys.readouterr().out.splitlines() if '"error"' in line]
    assert receipts==[
        dict(stage='worker',error='processing_request_failed',detail_code='Loop responsibility requires exact source evidence',
             action='submit',http_status=422),
        dict(stage='worker',error='processing_request_failed',action='submit',http_status=422)]


def test_adapter_released_rejection_logs_the_failed_attempt_and_drops_the_lease(native,monkeypatch,capsys):
    config,trace,calls=native
    monkeypatch.setenv('AUTO_RELEASE','consolidation_schema_invalid')
    assert worker.tick(runner,config,consolidate_now=True)==1  # the rejected attempt still fails the tick
    output=[json.loads(line) for line in capsys.readouterr().out.splitlines()]
    assert [row for row in output if row.get('error')]==[
        dict(stage='worker',error='processing_request_failed',detail_code='consolidation_schema_invalid',
             action='submit',http_status=422)]
    # Finishing requires no active lease: the released job left the heartbeat without a model release.
    assert output[-1]==dict(stage='worker_done',completed_jobs=1,model_calls=2,failed_attempts=1)
    assert [row['id'] for row in output if row.get('stage')=='worker_committed']==['second']
    assert not any(path=='/work/release' for path,_ in calls)  # nothing left for the host to give back
    # About ten renewal intervals pass after the release; at most an already started one names the job.
    assert sum(path=='/work/renew' and command['id']=='first' for path,command in calls)<=2
    assert [row['type'] for row in map(json.loads,trace.read_text().splitlines())]==['prompt']


def test_system_prompt_no_longer_asks_the_model_to_release_rejected_jobs():
    text=' '.join(worker.SYSTEM.split())
    assert 'After a rejected submission, release that job' not in text
    assert 'The adapter itself releases a job whose submitted output the service rejects with a validation code.' in text
    # Keyed on state, so a rejection the adapter did not release (conflict, unconfirmed release) is still given back.
    assert 'A job is released only when the result says released; never call release for it then' in text
    assert 'continue with a fresh claim of unrelated work.' in text
    assert 'After any other rejected submission the job is still in current work: release it yourself' in text
    assert 'A fresh later claim supplies rejection feedback.' in text
    # Neighbouring instructions are unchanged.
    assert 'Do not repeat an unchanged failed submission.' in text
    assert 'If an operation outcome is uncertain, inspect status before retrying.' in text


def test_worker_receipt_keeps_fixed_protocol_rejection_code(native,monkeypatch,capsys):
    config,trace,calls=native
    monkeypatch.setenv('FAIL_DETAIL','Invalid processing command')
    assert worker.tick(runner,config,consolidate_now=True)==1
    receipts=[json.loads(line) for line in capsys.readouterr().out.splitlines() if '"error"' in line]
    assert receipts[0]==dict(stage='worker',error='processing_request_failed',detail_code='Invalid processing command',
                             action='submit',http_status=422)


def test_reopened_kind_is_not_treated_as_exhausted_and_due_kinds_reach_adapter(native,monkeypatch,capsys):
    config,trace,calls=native
    monkeypatch.setenv('REOPEN','1')
    monkeypatch.setenv('ELIGIBLE','1')
    hour=time.gmtime().tm_hour
    config.update(consolidation_start=f'{(hour+2)%24:02}:00',consolidation_end=f'{(hour+3)%24:02}:00')
    seen={}
    original=worker.subprocess.Popen
    def popen(argv,**kwargs):
        if 'MEMENTO_WORKER_KINDS' in (kwargs.get('env') or {}):seen['kinds']=json.loads(kwargs['env']['MEMENTO_WORKER_KINDS'])
        return original(argv,**kwargs)
    monkeypatch.setattr(worker.subprocess,'Popen',popen)
    assert worker.tick(runner,config)==0
    assert seen['kinds']==['extract']  # closed window: consolidation never seeded as available
    output=capsys.readouterr().out
    assert '"id":"late"' in output and '"completed_jobs":1' in output


@pytest.mark.parametrize('older_runner',[False,True])
def test_adapter_receives_exactly_the_validation_codes_it_may_release(native,monkeypatch,older_runner):
    config,trace,calls=native
    seen={}
    original=worker.subprocess.Popen
    def popen(argv,**kwargs):
        env=kwargs.get('env') or {}
        if 'MEMENTO_WORKER_KINDS' in env:seen['codes']=env.get('MEMENTO_WORKER_VALIDATION_CODES')
        return original(argv,**kwargs)
    monkeypatch.setattr(worker.subprocess,'Popen',popen)
    if older_runner:
        # A processor asset newer than its runner: no codes, so the adapter never releases by itself.
        monkeypatch.delattr(runner,'WORK_VALIDATION_CODES')
    assert worker.tick(runner,config,consolidate_now=True)==0
    codes=json.loads(seen['codes'])
    if older_runner:
        assert codes==[]
    else:
        frozen=json.loads((Path(__file__).parents[1]/'crates/domain/src/pipeline_assets/validation-codes.json').read_text())
        assert codes==sorted(frozen)
        assert 'Invalid processing command' not in codes and 'Invalid request fields' not in codes


def test_committed_submit_reconciled_by_failed_renewal_keeps_its_delayed_next_lease(native,monkeypatch,capsys):
    config,trace,calls=native
    monkeypatch.setenv('RENEW_FALSE','first')
    monkeypatch.setenv('SUBMIT_DELAY','.4')
    assert worker.tick(runner,config,consolidate_now=True)==0
    records=[json.loads(row) for row in trace.read_text().splitlines()]
    assert [row['type'] for row in records]==['prompt']  # no abort: the in-flight submit settles
    output=[json.loads(line) for line in capsys.readouterr().out.splitlines()]
    assert [row for row in output if row.get('stage')=='worker_reconciled']==[dict(stage='worker_reconciled',id='first',state='done')]
    assert [row['id'] for row in output if row.get('stage')=='worker_committed']==['second']
    assert output[-1]['stage']=='worker_done' and output[-1]['completed_jobs']==2
    assert any(path=='/work/renew' and command['id']=='second' for path,command in calls)
    assert not any(path=='/work/release' for path,_ in calls)


def test_failed_renewal_of_unfinished_work_still_stops_and_releases(native,monkeypatch):
    config,trace,calls=native
    monkeypatch.setenv('RENEW_FALSE','first')
    monkeypatch.setenv('STATUS_STATE','leased')
    monkeypatch.setenv('SUBMIT_DELAY','.4')  # loss is observed while the unit is still in progress
    with pytest.raises(runner.RunnerError,match='lease rejected by service before completion'):
        worker.tick(runner,config,consolidate_now=True)
    assert [command for path,command in calls if path=='/work/release']==[dict(id='first',owner='lease-a',error='cli_failed')]


def test_unreachable_renewal_is_reported_apart_from_rejection(native,monkeypatch):
    config,trace,calls=native
    monkeypatch.setenv('RENEW_UNREACHABLE','first')
    monkeypatch.setenv('STATUS_STATE','leased')
    monkeypatch.setenv('SUBMIT_DELAY','.4')
    # Message split only: an unanswered renewal still stops and releases the unit.
    with pytest.raises(runner.RunnerError,match='lease renewal unreachable before completion'):
        worker.tick(runner,config,consolidate_now=True)
    assert [command for path,command in calls if path=='/work/release']==[dict(id='first',owner='lease-a',error='cli_failed')]


def test_removed_lease_forgets_its_renewal_loss():
    leases=runner.Leases(None,[dict(id='job',owner='lease-a')],60)
    leases.lost['job']='rejected'
    leases.remove('job')
    assert leases.lost_reason('job') is None and not leases.is_lost('job')


def test_reconciled_submit_that_never_settles_is_bounded_by_unit_deadline(native,monkeypatch):
    config,trace,calls=native
    config['deadline_seconds']=.3
    monkeypatch.setenv('RENEW_FALSE','first')
    monkeypatch.setenv('HANG','1')
    began=time.monotonic()
    with pytest.raises(runner.RunnerError,match='deadline'):
        worker.tick(runner,config,consolidate_now=True)
    assert time.monotonic()-began<3
    records=[json.loads(row) for row in trace.read_text().splitlines()]
    assert [row['type'] for row in records]==['prompt']
    assert not any(path=='/work/release' for path,_ in calls)  # committed work is never released
    with pytest.raises(ProcessLookupError):os.kill(records[0]['pid'],0)


def test_reconciled_boundary_commit_still_rotates_once_without_abandoning_work(native,monkeypatch,capsys):
    config,trace,calls=native
    monkeypatch.setenv('BOUNDARY','1')
    monkeypatch.setenv('RENEW_FALSE','checkpoint')
    monkeypatch.setenv('SUBMIT_DELAY','.4')
    assert worker.tick(runner,config,consolidate_now=True)==0
    records=[json.loads(row) for row in trace.read_text().splitlines()]
    assert [row['type'] for row in records]==['prompt','abort','new_session','prompt']
    output=[json.loads(line) for line in capsys.readouterr().out.splitlines()]
    assert [row['id'] for row in output if row.get('stage')=='worker_reconciled']==['checkpoint']
    assert output[-1]['stage']=='worker_done' and output[-1]['completed_jobs']==3
    assert not any(path=='/work/release' for path,_ in calls)


@pytest.mark.parametrize('cause,reported', [
    ('login_rejected', 'native worker generation failed: login_rejected'),
    ('private provider text', 'native worker generation failed'),
])
def test_failed_generation_names_only_a_fixed_cause(native, monkeypatch, cause, reported):
    config, _, _ = native
    monkeypatch.setenv('FAIL_CAUSE', cause)
    with pytest.raises(runner.RunnerError) as failure:
        worker.tick(runner, config, consolidate_now=True)
    assert str(failure.value) == reported


def test_schedule_is_an_optional_pool_header_only(monkeypatch):
    import io
    service = runner.Service('http://127.0.0.1:1')
    sent = []
    def post(request, timeout):
        sent.append((request.get_header('X-memento-consolidation-window'), json.loads(request.data)))
        return io.BytesIO(b'{}')
    monkeypatch.setattr(service.opener, 'open', post)
    command = {'kind': 'extract', 'policies': True}
    service.post('/work/pool', command)
    service.consolidation_window = 'UTC 02:00 07:00'
    service.post('/work/pool', command)
    service.post('/work', {})
    assert sent == [(None, command), ('UTC 02:00 07:00', command), (None, {})]
