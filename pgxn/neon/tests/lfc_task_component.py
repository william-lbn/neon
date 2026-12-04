"""原 C 入口与原升级/降级脚本的真实 PG 验证；目录基线是显式测试夹具。

不安装完整 Neon 扩展或连接 Pageserver，不赋予集群/物理释放资格。
"""
import json
import re
import time


def quote(value):
    return "'" + value.replace("'", "''") + "'"


def task_receipt(session, ticket, abandon=False):
    function = 'abandon_prewarm_task' if abandon else 'get_prewarm_task'
    receipt = json.loads(session.query(f'SELECT neon.{function}({quote(ticket)})')[0])
    assert receipt['version'] == 2 and receipt['scope'] == 'original_prewarmer_task'
    assert receipt['ticket'] == ticket and receipt['release_authorized'] is False
    return receipt


def run_task_checks(controller, other, session_type, pg, socket, port, source, module):
    # 只复制待验升级/降级 SQL；1.19 是空目录夹具，不能称作完整扩展安装。
    extension = pg/'share/postgresql/extension'
    assert extension.is_dir()
    for before, after in [('1.19', '1.20'), ('1.20', '1.19'), ('1.21', '1.22'), ('1.22', '1.21')]:
        name = f'neon--{before}--{after}.sql'
        assert name in (source/'Makefile').read_text()
        target = extension/f'lfc_task_probe--{before}--{after}.sql'
        target.write_bytes((source/name).read_bytes())
        target.chmod(0o644)
    assert "default_version = '1.23'" in (source/'neon.control').read_text()
    control = extension/'lfc_task_probe.control'
    control.write_text(f"default_version='1.20'\nrelocatable=true\nmodule_pathname='{module}'\n")
    control.chmod(0o644)
    baseline = extension/'lfc_task_probe--1.19.sql'
    baseline.write_text('-- Isolated empty catalog fixture, not a Neon product baseline.\n')
    baseline.chmod(0o644)
    intermediate = extension/'lfc_task_probe--1.20--1.21.sql'
    intermediate.write_text('-- Unchanged access-feature migration is outside this fixture.\n')
    intermediate.chmod(0o644)
    controller.query('CREATE SCHEMA neon')
    controller.query("CREATE EXTENSION lfc_task_probe SCHEMA neon VERSION '1.19'")
    assert controller.query("SELECT to_regprocedure('neon.begin_prewarm_task()') IS NULL") == ['t']
    controller.query("ALTER EXTENSION lfc_task_probe UPDATE TO '1.20'")
    controller.query("CREATE ROLE lfc_observer; CREATE ROLE lfc_other LOGIN SUPERUSER")
    controller.query("CREATE FUNCTION task_error(statement text) RETURNS text LANGUAGE plpgsql AS $$ "
                     "BEGIN EXECUTE statement; RETURN '00000'; EXCEPTION WHEN query_canceled THEN "
                     "RETURN SQLSTATE; WHEN OTHERS THEN RETURN SQLSTATE; END $$")
    controller.query("CREATE FUNCTION task_run_result(ticket text, workers integer) RETURNS jsonb "
                     "LANGUAGE plpgsql AS $$ BEGIN RETURN jsonb_build_object('sqlstate','00000',"
                     "'receipt',neon.prewarm_local_cache_task(lfc_test_manifest(),ticket,workers)); "
                     "EXCEPTION WHEN query_canceled THEN RETURN jsonb_build_object('sqlstate',SQLSTATE); "
                     "WHEN OTHERS THEN RETURN jsonb_build_object('sqlstate',SQLSTATE); END $$")
    controller.query(f"CREATE FUNCTION unsafe_task_alias() RETURNS text AS {quote(str(module))},"
                     "'begin_prewarm_task' LANGUAGE C")

    def error(statement, session=controller):
        return session.query(f'SELECT task_error({quote(statement)})')[0]

    # PUBLIC 目录权限与 C 入口各自拦截；另建函数别名也不能绕过维护身份。
    for signature in ['begin_prewarm_task()', 'prewarm_local_cache_task(bytea,text,integer)',
                      'get_prewarm_task(text)', 'abandon_prewarm_task(text)']:
        assert controller.query('SELECT has_function_privilege(\'lfc_observer\',' +
                                quote('neon.'+signature) + ",'EXECUTE')") == ['f']
    controller.query('GRANT USAGE ON SCHEMA neon TO lfc_observer')
    controller.query('SET ROLE lfc_observer')
    assert error('SELECT neon.begin_prewarm_task()') == '42501'
    assert error('SELECT unsafe_task_alias()') == '42501'
    controller.query('RESET ROLE')

    ticket = controller.query('SELECT neon.begin_prewarm_task()')[0]
    assert re.fullmatch('[0-9a-f]{16}:[0-9a-f]{64}', ticket)
    reserved = task_receipt(other, ticket)
    assert reserved['state'] == 'reserved' and not reserved['quiescent'] and reserved['counters'] is None
    assert error(f'SELECT neon.prewarm_local_cache_task(lfc_test_manifest(),{quote(ticket)})', other) == '55000'
    assert task_receipt(controller, ticket) == reserved
    for bad in [ticket[:-1], ticket.upper(), '0'*16+ticket[16:],
                ticket[:17]+('0' if ticket[17] != '0' else '1')+ticket[18:]]:
        assert error(f'SELECT neon.get_prewarm_task({quote(bad)})') == '55000'
    foreign = session_type(pg/'bin/psql', socket, port, user='lfc_other')
    try:
        assert error(f'SELECT neon.get_prewarm_task({quote(ticket)})', foreign) == '55000'
    finally:
        foreign.close()
    controller.query('CREATE DATABASE lfc_other_db')
    foreign = session_type(pg/'bin/psql', socket, port, database='lfc_other_db')
    try:
        foreign.query("CREATE FUNCTION task_error(statement text) RETURNS text LANGUAGE plpgsql AS $$ "
                      "BEGIN EXECUTE statement; RETURN '00000'; EXCEPTION WHEN OTHERS THEN RETURN SQLSTATE; END $$")
        foreign.query(f"CREATE FUNCTION foreign_task(text) RETURNS jsonb AS {quote(str(module))},"
                      "'get_prewarm_task' LANGUAGE C STRICT")
        assert error(f'SELECT foreign_task({quote(ticket)})', foreign) == '55000'
    finally:
        foreign.close()

    controller.query('SELECT lfc_test_network_mode(1)')
    completed = json.loads(controller.query(f'SELECT task_run_result({quote(ticket)},2)')[0])
    assert completed['sqlstate'] == '00000', completed
    frozen = completed['receipt']
    assert frozen['ticket'] == ticket and frozen['state'] == 'stopped' and frozen['quiescent']
    assert frozen['counters'] == {'total_pages':7,'prewarmed_pages':0,'skipped_pages':7,'active_workers':0}
    assert error(f'SELECT neon.prewarm_local_cache_task(lfc_test_manifest(),{quote(ticket)})') == '55000'
    successor = other.query('SELECT neon.begin_prewarm_task()')[0]
    superseded = task_receipt(controller, ticket)
    assert superseded['state'] == 'superseded' and superseded['quiescent'] and superseded['counters'] is None
    assert frozen['counters']['total_pages'] == 7
    assert task_receipt(controller, successor, abandon=True)['quiescent']

    # 只剩有界预约时，事务回滚、原 Backend 退出或期限可收尾；真实资源不能靠时钟结算。
    controller.query('BEGIN')
    rollback_ticket = controller.query('SELECT neon.begin_prewarm_task()')[0]
    controller.query('ROLLBACK')
    assert task_receipt(other, rollback_ticket)['state'] == 'reserved'
    assert task_receipt(other, rollback_ticket, abandon=True)['quiescent']
    temporary = session_type(pg/'bin/psql', socket, port)
    exiting = temporary.query('SELECT neon.begin_prewarm_task()')[0]
    temporary.close()
    assert task_receipt(controller, exiting)['quiescent']
    expired = controller.query('SELECT neon.begin_prewarm_task()')[0]
    time.sleep(5.1)
    successor = other.query('SELECT neon.begin_prewarm_task()')[0]
    assert task_receipt(controller, expired)['state'] == 'superseded'
    assert error(f'SELECT neon.prewarm_local_cache_task(lfc_test_manifest(),{quote(expired)})') == '55000'
    assert task_receipt(other, successor)['state'] == 'reserved'
    assert task_receipt(controller, successor, abandon=True)['quiescent']

    for stage in [1, 2, 3, 4]:
        controller.query(f'SELECT lfc_test_error_stage({stage})')
        failing = controller.query('SELECT neon.begin_prewarm_task()')[0]
        assert json.loads(controller.query(f'SELECT task_run_result({quote(failing)},2)')[0]) == {'sqlstate':'XX000'}
        assert task_receipt(other, failing)['quiescent']
        controller.query('SELECT lfc_test_error_stage(0)')

    owner_pid = int(other.query('SELECT pg_backend_pid()')[0])
    controller.query('SELECT lfc_test_network_mode(2)')
    cancelled = other.query('SELECT neon.begin_prewarm_task()')[0]
    other.send(f'SELECT task_run_result({quote(cancelled)},1)')
    deadline = time.monotonic() + 5
    while controller.query('SELECT lfc_test_network_requests()') == ['0']:
        assert time.monotonic() < deadline
        time.sleep(0.01)
    assert controller.query(f'SELECT pg_cancel_backend({owner_pid})') == ['t']
    assert json.loads(other.result()[0]) == {'sqlstate':'57014'}
    assert task_receipt(controller, cancelled)['quiescent']

    controller.query('SELECT lfc_test_limit(0)')
    skipped = controller.query('SELECT neon.begin_prewarm_task()')[0]
    empty = json.loads(controller.query(f'SELECT task_run_result({quote(skipped)},1)')[0])
    assert empty['sqlstate'] == '00000' and empty['receipt']['quiescent']
    assert empty['receipt']['counters'] is None
    controller.query('SELECT lfc_test_limit(32); SELECT lfc_test_network_mode(1)')
    assert other.query('SELECT lfc_test_fill(8)') == ['t']
    assert other.query('SELECT lfc_test_fill(13)') == ['t']

    controller.query('DROP FUNCTION task_run_result(text,integer)')
    controller.query("ALTER EXTENSION lfc_task_probe UPDATE TO '1.19'")
    assert controller.query("SELECT to_regprocedure('neon.begin_prewarm_task()') IS NULL") == ['t']
    controller.query("ALTER EXTENSION lfc_task_probe UPDATE TO '1.20'")
    controller.query("CREATE FUNCTION task_run_result(ticket text, workers integer) RETURNS jsonb "
                     "LANGUAGE plpgsql AS $$ BEGIN RETURN jsonb_build_object('sqlstate','00000',"
                     "'receipt',neon.prewarm_local_cache_task(lfc_test_manifest(),ticket,workers)); "
                     "EXCEPTION WHEN query_canceled THEN RETURN jsonb_build_object('sqlstate',SQLSTATE); "
                     "WHEN OTHERS THEN RETURN jsonb_build_object('sqlstate',SQLSTATE); END $$")
    controller.query("ALTER EXTENSION lfc_task_probe UPDATE TO '1.22'")
    controller.query("ALTER EXTENSION lfc_task_probe UPDATE TO '1.21'")
    assert controller.query("SELECT to_regprocedure('neon.get_prewarm_task_readback(text)') IS NULL") == ['t']
    controller.query("ALTER EXTENSION lfc_task_probe UPDATE TO '1.22'")
    assert controller.query("SELECT has_function_privilege('lfc_observer','neon.get_prewarm_task_readback(text)','EXECUTE')") == ['f']
    controller.query("SET ROLE lfc_observer")
    assert error(f'SELECT neon.get_prewarm_task_readback({quote(ticket)})') == '42501'
    controller.query("RESET ROLE")
    changed = ticket[:17] + ('0' if ticket[17] != '0' else '1') + ticket[18:]
    assert error(f'SELECT neon.get_prewarm_task_readback({quote(changed)})') == '55000'
    return ['actual original task begin/run/observe/abandon SQL lifecycle',
            'SQL catalog upgrade/downgrade scripts and independent C superuser enforcement',
            'original Backend execution and user/database ticket binding',
            'actual ticket forgery, malformed identity and replay rejected',
            'frozen result isolated from superseding task counters',
            'zero-resource reservation rollback, exit and expiry',
            'original task ERROR cleanup before/after DSM and worker publication',
            'original ticket cancellation and zero-resource skip',
            'versioned response evidence upgrade/downgrade, authorization and signed ticket']



def run_reservation_exit_checks(controller, session_type, pg, socket, port, source, module):
    extension = pg/'share/postgresql/extension'
    for before, after in [('1.19', '1.20'), ('1.22', '1.23'), ('1.23', '1.22')]:
        name = f'neon--{before}--{after}.sql'
        assert name in (source/'Makefile').read_text()
        target = extension/f'lfc_reservation_probe--{before}--{after}.sql'
        target.write_bytes((source/name).read_bytes())
        target.chmod(0o644)
    (extension/'lfc_reservation_probe.control').write_text(
        f"default_version='1.23'\nrelocatable=true\nmodule_pathname='{module}'\n")
    (extension/'lfc_reservation_probe--1.19.sql').write_text('-- Isolated empty catalog fixture.\n')
    (extension/'lfc_reservation_probe--1.20--1.22.sql').write_text('-- Readback functions are outside scope.\n')
    for generated in ('lfc_reservation_probe.control', 'lfc_reservation_probe--1.19.sql',
                      'lfc_reservation_probe--1.20--1.22.sql'):
        (extension/generated).chmod(0o644)
    controller.query('CREATE SCHEMA neon')
    controller.query("CREATE EXTENSION lfc_reservation_probe SCHEMA neon VERSION '1.19'")
    controller.query("ALTER EXTENSION lfc_reservation_probe UPDATE TO '1.22'")
    assert controller.query("SELECT to_regprocedure('neon.get_prewarm_reservation_guard()') IS NULL") == ['t']
    controller.query("ALTER EXTENSION lfc_reservation_probe UPDATE TO '1.23'")
    controller.query('CREATE ROLE lfc_guard_secondary SUPERUSER')
    controller.query('CREATE ROLE lfc_guard_viewer')
    controller.query("CREATE FUNCTION exit_error(statement text) RETURNS text LANGUAGE plpgsql AS $$ "
                     "BEGIN EXECUTE statement; RETURN '00000'; "
                     "EXCEPTION WHEN OTHERS THEN RETURN SQLSTATE; END $$")
    for function in ('get_prewarm_reservation_guard()', 'observe_prewarm_reservation_exit(text)'):
        assert controller.query("SELECT has_function_privilege('lfc_guard_viewer',"
                                + quote('neon.' + function) + ",'EXECUTE')") == ['f']

    def check(guard, expected):
        assert controller.query('SELECT neon.observe_prewarm_reservation_exit('+quote(guard)+')') == [expected]

    original = session_type(pg/'bin/psql', socket, port)
    try:
        guard = original.query('SELECT neon.get_prewarm_reservation_guard()')[0]
        assert re.fullmatch('[0-9a-f]{16}:[0-9a-f]{64}', guard)
        check(guard, 'f')
        # Do not process the begin response before checking the original Backend.
        original.send('SELECT neon.begin_prewarm_task()')
        check(guard, 'f')
        ticket = original.result()[0]
        assert task_receipt(controller, ticket)['state'] == 'reserved'
        bad_calls = ('SELECT neon.get_prewarm_task('+quote(guard)+')',
                     'SELECT neon.observe_prewarm_reservation_exit('+quote(ticket)+')')
        for call in bad_calls:
            assert controller.query('SELECT exit_error('+quote(call)+')') == ['55000']
        controller.query('SET ROLE lfc_guard_secondary')
        call = 'SELECT neon.observe_prewarm_reservation_exit('+quote(guard)+')'
        assert controller.query('SELECT exit_error('+quote(call)+')') == ['55000']
        controller.query('RESET ROLE')
    finally:
        original.close()
    deadline = time.monotonic() + 3
    while controller.query('SELECT neon.observe_prewarm_reservation_exit('+quote(guard)+')') == ['f']:
        assert time.monotonic() < deadline, 'original reservation Backend never reached native exit'
        time.sleep(0.02)
    check(guard, 't')
    assert task_receipt(controller, ticket)['quiescent']
    successor = controller.query('SELECT neon.begin_prewarm_task()')[0]
    check(guard, 't')
    assert task_receipt(controller, successor)['state'] == 'reserved'
    assert task_receipt(controller, successor, abandon=True)['quiescent']
    no_dispatch = session_type(pg/'bin/psql', socket, port)
    try:
        undispatched = no_dispatch.query('SELECT neon.get_prewarm_reservation_guard()')[0]
        check(undispatched, 'f')
    finally:
        no_dispatch.close()
    deadline = time.monotonic() + 3
    while controller.query('SELECT neon.observe_prewarm_reservation_exit('+quote(undispatched)+')') == ['f']:
        assert time.monotonic() < deadline, 'undispatched Backend never reached native exit'
        time.sleep(0.02)
    check(undispatched, 't')
    controller.query("ALTER EXTENSION lfc_reservation_probe UPDATE TO '1.22'")
    assert controller.query("SELECT to_regprocedure('neon.get_prewarm_reservation_guard()') IS NULL") == ['t']
    assert controller.query("SELECT to_regprocedure('neon.observe_prewarm_reservation_exit(text)') IS NULL") == ['t']
    assert controller.query("SELECT to_regprocedure('neon.begin_prewarm_task()') IS NOT NULL") == ['t']
    return ['upgrade_and_downgrade', 'maintenance_only', 'live_backend_held', 'receipt_domains_separate',
            'different_actor_rejected', 'lost_begin_exact_backend_exit', 'successor_unchanged', 'unsubmitted_begin_exit']
