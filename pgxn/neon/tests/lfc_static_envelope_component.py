"""真实原生静态窗口语义；无Root预算证书/Guest/Host/Pageserver资格。"""
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import time
from lfc_pg_component import Session
from lfc_task_component import quote


def gone(pid):
    for _ in range(400):
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return
        time.sleep(0.01)
    raise AssertionError('original PG Backend remains alive')


def run(root, fixture, major, *, disconnect_only=False):
    source = Path(__file__).resolve().parent.parent
    installed = Path(os.environ[f'NEON_TEST_PG_PREFIX_{major}']).resolve()
    pg = fixture/f'pg{major}'
    shutil.copytree(installed, pg)
    build = fixture/f'build{major}'
    build.mkdir()
    module = fixture/f'lfc_static_probe{major}.so'
    flags = []
    for option in ('--cppflags', '--cflags'):
        flags += shlex.split(subprocess.check_output([installed/'bin/pg_config', option], text=True))
    flags += ['-fPIC', '-Werror=implicit-function-declaration', '-DNEON_LFC_REAL_COMMUNICATOR',
              '-DNEON_LFC_PREWARM_LIBRARY="'+str(module)+'"',
              '-I'+str(installed/'include/postgresql/server'), '-I'+str(installed/'include'), '-I'+str(source)]
    objects = []
    for name in ('tests/lfc_pg_probe.c', 'hll.c', 'neon_utils.c', 'dsg_control.c'):
        target = build/(Path(name).stem+'.o')
        subprocess.run(['cc', *flags, '-c', str(source/name), '-o', str(target)], check=True)
        objects.append(str(target))
    subprocess.run(['cc', '-shared', *objects, '-lcurl', '-lm', '-o', str(module)], check=True)
    module.chmod(0o644)
    extension = pg/'share/postgresql/extension'
    (extension/'lfc_static_probe.control').write_text(
        f"default_version='1.21'\nrelocatable=true\nmodule_pathname='{module}'\n")
    # 原1.20任务SQL和原1.21管理SQL均真实使用；旧更早目录是明确测试夹具。
    (extension/'lfc_static_probe--1.20.sql').write_bytes((source/'neon--1.19--1.20.sql').read_bytes())
    (extension/'lfc_static_probe--1.20--1.21.sql').write_bytes((source/'neon--1.20--1.21.sql').read_bytes())
    socket = fixture/f'socket{major}'
    socket.mkdir(mode=0o700)
    as_user = []
    if os.geteuid() == 0:
        subprocess.run(['chown', '-R', '65534:65534', str(pg), str(socket)], check=True)
        as_user = ['runuser', '--user', 'nobody', '--']
    data = fixture/f'data{major}'
    env = {k: v for k, v in os.environ.items() if not k.startswith('NEON_DSG')}
    wire = 'v1:1:67108864:67108864:65536:65536:65536:1:16:100000:1000:5000'
    wire_hash = hashlib.sha256(wire.encode('ascii')).hexdigest()
    env.update(NEON_DSGA_CACHE_ALLOCATION_CONTROL_V1='enabled-v1',
               NEON_DSGA_PREWARM_ENVELOPE_V1=wire,
               NEON_DSGA_PREWARM_SOURCE_V1='v1:'+':'.join(['a'*64, 'b'*64, 'c'*64, wire_hash]))
    if major == 18:
        env['NEON_DSGA_PG18_NATIVE_ARRAYS'] = 'test-v1:8192'
    subprocess.run([*as_user, str(pg/'bin/initdb'), '-D', str(data), '-A', 'trust', '-U', 'dsga_unit', '--no-sync'], env=env, check=True)
    port = 48000+major
    with (data/'postgresql.conf').open('a') as config:
        config.write(f"\nlisten_addresses=''\nunix_socket_directories='{socket}'\nport={port}\n"
            f"shared_preload_libraries='{module}'\nshared_buffers='8MB'\n"
            "enable_dynamic_shared_buffers=on\nmax_shared_buffers='64MB'\n"
            "neon.dsg_vm_uid='lfc-static-vm'\nneon.dsg_compute_instance_id='lfc-static-compute'\n"
            "neon.max_file_cache_size='64MB'\nneon.file_cache_size_limit='32MB'\n"
            "autovacuum=off\nmax_connections=10\nmax_worker_processes=2\nmax_logical_replication_workers=0\n")
    sessions = []
    started = False
    checks = []
    try:
        subprocess.run([*as_user, str(pg/'bin/pg_ctl'), '-D', str(data), '-l', str(data/'server.log'), '-w', '-t', '30', 'start'], env=env, check=True)
        started = True
        def session():
            value = Session(pg/'bin/psql', socket, port)
            sessions.append(value)
            return value
        c = session()
        c.query("CREATE SCHEMA neon; CREATE EXTENSION lfc_static_probe SCHEMA neon VERSION '1.20'; ALTER EXTENSION lfc_static_probe UPDATE TO '1.21'")
        for name, args, returns, symbol in [
            ('static_meta', 'integer', 'bytea', 'get_local_cache_state'),
            ('static_fence', 'text', 'jsonb', 'neon_dsg_fence_issuer'),
            ('lfc_test_fill', 'integer', 'boolean', 'lfc_test_fill'),
            ('lfc_test_manifest', '', 'bytea', 'lfc_test_manifest'),
            ('lfc_test_network_mode', 'integer', 'void', 'lfc_test_network_mode'),
            ('lfc_test_network_requests', '', 'integer', 'lfc_test_network_requests')]:
            c.query(f'CREATE FUNCTION {name}({args}) RETURNS {returns} AS {quote(str(module))},{quote(symbol)} LANGUAGE C')
        c.query("CREATE FUNCTION static_error(statement text) RETURNS text LANGUAGE plpgsql AS $$ BEGIN EXECUTE statement; RETURN '00000'; "
                "EXCEPTION WHEN query_canceled THEN RETURN SQLSTATE; WHEN OTHERS THEN RETURN SQLSTATE; END $$")
        def error(statement, actor=c):
            return actor.query('SELECT static_error('+quote(statement)+')')[0]
        def state():
            return json.loads(c.query('SELECT neon.neon_dsg_lfc_state()')[0])
        before = state()
        assert before['phase'] == 'bootstrap_closed' and before['observed']['shared_limit_bytes'] == '0'
        assert before['original'] is None and not before['observed']['original_current']
        assert error("SET neon.file_cache_size_limit='48MB'") != '00000'
        c.query("ALTER SYSTEM SET neon.file_cache_size_limit='48MB'")
        assert c.query('SELECT pg_reload_conf()') == ['t']
        time.sleep(0.15)
        assert state()['observed']['shared_limit_bytes'] == '0'
        assert c.query('SELECT static_meta(NULL) IS NULL') == ['t']
        assert error('SELECT neon.begin_prewarm_task()') == '55000'
        checks.append('cold_birth_and_legacy_guc_cannot_allocate_or_claim_prewarm')

        fact = json.loads(c.query('SELECT neon.neon_lfc_prewarm_envelope()')[0])
        assert fact['supported'] and fact['present']
        assert fact['instance']['pg_boot_id'] == before['observed']['pg_boot_id']
        assert fact['source'] == dict(runtime_document_sha256='a'*64, resource_source_sha256='b'*64,
                                     native_policy_sha256='c'*64, envelope_wire_sha256=wire_hash)
        e, cost = fact['envelope'], fact['native_cost']
        assert e['protocol_version'] == 1 and e['enabled'] and e['workers_max'] == 1 and e['batch_pages_max'] == 16
        assert e['metadata_decoded_max_bytes'] == '65536' and cost['supported'] and cost['requires_original_private_base']
        assert cost['communicator_slots'] == '16' and cost['metadata_input_upper_bytes'] == str(3*65536)
        assert int(cost['pg_private_required_bytes']) <= int(e['pg_private_reserve_bytes'])
        checks.append('trusted_canonical_static_source_and_full_R_checked_cost_readback')

        c.query('CREATE ROLE static_observer; GRANT USAGE ON SCHEMA neon TO static_observer; SET ROLE static_observer')
        assert error('SELECT neon.neon_lfc_prewarm_envelope()') == '42501'
        c.query('RESET ROLE')
        checks.append('getter_catalog_and_native_administrator_gate')

        instance = fact['instance']
        fence = {'protocol_version':1, 'instance':instance, 'issuer_epoch':'1'}
        actual = json.loads(c.query('SELECT static_fence('+quote(json.dumps(fence))+')')[0])
        assert actual['disposition'] == 'fenced'
        observed = state()['observed']
        request = {'protocol_version':1, 'key':{'instance':instance, 'issuer_epoch':'1', 'revision':'1',
                    'operation_id':{'high':'1','low':'2'}}, 'step_ordinal':'1',
                   'expected_capacity_generation':observed['capacity_generation'],
                   'expected_lfc_generation':observed['lfc_generation'], 'expected_lfc_sequence':observed['lfc_sequence'],
                   'from_limit_bytes':'0', 'to_limit_bytes':str(32<<20), 'allocation_plan_sha256':'d'*64,
                   'budget_commitment_id':'explicit-component-parent-held-not-root-proof',
                   'deadline_unix_ms':str(int(time.time()*1000)+30000)}
        applied = json.loads(c.query('SELECT neon.neon_dsg_lfc_allocate('+quote(json.dumps(request))+')')[0])
        assert applied['disposition'] == 'applied' and applied['observed']['original_current']
        assert not applied['observed']['release_authorized'] and not applied['observed']['kernel_release_proven']
        assert c.query('SELECT lfc_test_fill(1000)') == ['t']
        checks.append('original_native_first_allocation_from_cold_without_release_credit')

        if disconnect_only:
            c.query('SELECT lfc_test_network_mode(5)')
            actor = session()
            pid = int(actor.query('SELECT pg_backend_pid()')[0])
            ticket = actor.query('SELECT neon.begin_prewarm_task()')[0]
            prewarm = 'SELECT neon.prewarm_local_cache_task(lfc_test_manifest(),'+quote(ticket)+',1)'
            assert error(prewarm, actor) == 'XX000'
            assert c.query('SELECT lfc_test_network_requests()') == ['1']
            stopped = json.loads(c.query('SELECT neon.get_prewarm_task('+quote(ticket)+')')[0])
            assert stopped['state'] == 'stopped' and stopped['quiescent'], stopped
            assert stopped['counters']['prewarmed_pages'] == 0 and not stopped['release_authorized'], stopped
            actor.close()
            gone(pid)

            c.query('SELECT lfc_test_network_mode(3)')
            successor = session()
            ticket = successor.query('SELECT neon.begin_prewarm_task()')[0]
            prewarm = 'SELECT neon.prewarm_local_cache_task(lfc_test_manifest(),'+quote(ticket)+',1)'
            recovered = json.loads(successor.query(prewarm)[0])
            assert recovered['state'] == 'stopped' and recovered['quiescent'], recovered
            assert recovered['counters']['prewarmed_pages'] == 7, recovered
            result = {'major': major, 'status': 'PASS',
                      'checks': ['managed_original_disconnect_fails_before_transport_retry',
                                 'new_original_reservation_can_complete_after_disconnect']}
            (root/f'evidence/{fixture.name}-pg{major}.json').write_text(json.dumps(result,indent=2)+'\n')
            print(json.dumps(result), flush=True)
            return

        provider = json.loads(c.query('SELECT neon.neon_dsg_provider_cost()')[0])
        assert provider['supported'] and provider['provider_cost_api_version'] == 1
        assert provider['cost']['minimum_buffers'] == 1024 and not provider['cost']['main_is_hugetlb']
        assert int(provider['cost']['normal_main_and_arrays_upper_bytes']) > 0
        assert provider['cost']['hugetlb_main_and_arrays_upper_bytes'] == '0'
        assert len(provider['cost']['arrays']) == 4
        for a in provider['cost']['arrays']:
            assert a['provider'] == 'normal' and not a['allocated_bytes_known'] and a['allocated_bytes'] is None
            assert not a['reserved_bytes_known'] and a['reserved_bytes'] is None
        checks.append('actual_Provider_ABI1_SQL_preserves_normal_unknown_and_birth_minimum')

        actor = session()
        pid = int(actor.query('SELECT pg_backend_pid()')[0])
        ticket = actor.query('SELECT neon.begin_prewarm_task()')[0]
        assert error('SELECT static_meta(NULL)') == '55000'
        c.query('SELECT neon.abandon_prewarm_task('+quote(ticket)+')')
        assert error('SELECT static_meta(NULL)') == '55000', 'abandon cannot retire live Backend payload window'
        actor.close();gone(pid)
        checks.append('reserved_and_abandoned_original_Backend_block_metadata_until_real_exit')

        exporter = session()
        pid = int(exporter.query('SELECT pg_backend_pid()')[0])
        assert int(exporter.query('SELECT octet_length(static_meta(NULL))')[0]) > 0
        assert error('SELECT neon.begin_prewarm_task()') == '55000'
        exporter.close();gone(pid)
        checks.append('serialization_window_stays_exclusive_until_original_Backend_disappears')

        actor = session();pid = int(actor.query('SELECT pg_backend_pid()')[0])
        ticket = actor.query('SELECT neon.begin_prewarm_task()')[0]
        assert error('SELECT neon.prewarm_local_cache_task(repeat(\'x\',65537)::bytea,'+quote(ticket)+',1)',actor) == '54000'
        actor.close();gone(pid)
        checks.append('metadata_budget_rejected_before_detoast_and_native_resource_creation')

        actor = session();pid = int(actor.query('SELECT pg_backend_pid()')[0])
        ticket = actor.query('SELECT neon.begin_prewarm_task()')[0]
        assert error('SELECT neon.prewarm_local_cache_task(lfc_test_manifest(),'+quote(ticket)+',2)',actor) != '00000'
        actor.close();gone(pid)
        checks.append('worker_count_cannot_borrow_an_unreserved_static_window')

        c.query('SELECT lfc_test_network_mode(3)')
        actor = session();pid = int(actor.query('SELECT pg_backend_pid()')[0])
        ticket = actor.query('SELECT neon.begin_prewarm_task()')[0]
        result = json.loads(actor.query('SELECT neon.prewarm_local_cache_task(lfc_test_manifest(),'+quote(ticket)+',1)')[0])
        assert result['quiescent'] and result['state'] == 'stopped'
        assert result['counters']['prewarmed_pages'] == 7 and result['counters']['active_workers'] == 0
        assert error('SELECT static_meta(NULL)') == '55000'
        actor.close();gone(pid)
        checks.append('real_frozen_R_worker_installs_pages_and_keeps_Backend_tail_serialized')

        result = {'major':major, 'status':'PASS', 'checks':checks,
                  'scope':'native cold/static window/Provider SQL component; no Root quota/Guest/Host release qualification'}
        (root/f'evidence/{fixture.name}-pg{major}.json').write_text(json.dumps(result,indent=2)+'\n')
        print(json.dumps(result), flush=True)
    finally:
        for session in reversed(sessions):
            if session.process.poll() is None:
                session.close()
        if started:
            subprocess.run([*as_user,str(pg/'bin/pg_ctl'),'-D',str(data),'-m','fast','-w','-t','60','stop'],env=env,check=True)
