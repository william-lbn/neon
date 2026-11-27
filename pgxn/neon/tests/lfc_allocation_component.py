"""真实 PG 原生 LFC 控制/接管测试；不连接 Pageserver、不授予 Root/Host 资格。"""
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import time
from lfc_pg_component import Session
from lfc_task_component import quote


def run(root, fixture, major):
    source = Path(__file__).resolve().parent.parent
    installed = Path(os.environ[f'NEON_TEST_PG_PREFIX_{major}']).resolve()
    pg = fixture / f'pg{major}'
    assert not pg.exists()
    shutil.copytree(installed, pg)
    build = fixture / f'build{major}'
    build.mkdir()
    module = fixture / f'lfc_allocation_probe{major}.so'
    flags = []
    for option in ['--cppflags', '--cflags']:
        flags += shlex.split(subprocess.check_output([installed/'bin/pg_config',option],text=True))
    flags += ['-fPIC', '-Werror=implicit-function-declaration', '-DNEON_LFC_REAL_COMMUNICATOR',
              '-DNEON_LFC_PREWARM_LIBRARY="'+str(module)+'"',
              '-I'+str(installed/'include/postgresql/server'), '-I'+str(installed/'include'), '-I'+str(source)]
    objects = []
    for name in ['tests/lfc_pg_probe.c','hll.c','neon_utils.c','dsg_control.c']:
        target = build/(Path(name).stem+'.o')
        subprocess.run(['cc',*flags,'-c',str(source/name),'-o',str(target)],check=True)
        objects.append(str(target))
    subprocess.run(['cc','-shared',*objects,'-lcurl','-lm','-o',str(module)],check=True)
    module.chmod(0o644)
    extension = pg/'share/postgresql/extension'
    for before,after in [('1.20','1.21'),('1.21','1.20')]:
        target = extension/f'lfc_allocation_probe--{before}--{after}.sql'
        target.write_bytes((source/f'neon--{before}--{after}.sql').read_bytes())
        target.chmod(0o644)
    (extension/'lfc_allocation_probe.control').write_text(
        f"default_version='1.21'\nrelocatable=true\nmodule_pathname='{module}'\n")
    (extension/'lfc_allocation_probe.control').chmod(0o644)
    (extension/'lfc_allocation_probe--1.20.sql').write_text('-- Explicit empty test catalog, not a product install.\n')
    (extension/'lfc_allocation_probe--1.20.sql').chmod(0o644)
    socket = fixture/f'socket{major}'
    socket.mkdir()
    if os.geteuid() == 0:
        subprocess.run(['chown','-R','65534:65534',str(pg),str(socket)],check=True)
    data = fixture/f'data{major}'
    data.mkdir(mode=0o700)
    if os.geteuid() == 0:
        subprocess.run(['chown','65534:65534',str(data)],check=True)
    as_user = ['runuser','--user','nobody','--'] if os.geteuid() == 0 else []
    env = {k:v for k,v in os.environ.items() if not k.startswith('NEON_DSG')}
    if major == 18:
        env['NEON_DSGA_PG18_NATIVE_ARRAYS'] = 'test-v1:8192'
    subprocess.run([*as_user,str(pg/'bin/initdb'),'-D',str(data),'-A','trust','-U','dsga_unit','--no-sync'],env=env,check=True)
    port = 47000+major
    with (data/'postgresql.conf').open('a') as config:
        config.write(f"\nlisten_addresses=''\nunix_socket_directories='{socket}'\nport={port}\n"
            f"shared_preload_libraries='{module}'\nshared_buffers='8MB'\n"
            "enable_dynamic_shared_buffers=on\nmax_shared_buffers='64MB'\n"
            "neon.dsg_vm_uid='lfc-allocation-vm'\nneon.dsg_compute_instance_id='lfc-allocation-compute'\n"
            "neon.max_file_cache_size='64MB'\nneon.file_cache_size_limit='32MB'\n"
            "autovacuum=off\nmax_connections=10\nmax_worker_processes=2\nmax_logical_replication_workers=0\n")
    sessions = []
    checks = []
    started = False
    try:
        subprocess.run([*as_user,str(pg/'bin/pg_ctl'),'-D',str(data),'-l',str(data/'server.log'),'-w','-t','30','start'],env=env,check=True)
        started = True
        c = Session(pg/'bin/psql',socket,port)
        sessions.append(c)
        c.query("CREATE SCHEMA neon; CREATE EXTENSION lfc_allocation_probe SCHEMA neon VERSION '1.20'; "
                "ALTER EXTENSION lfc_allocation_probe UPDATE TO '1.21'")
        for name,args,returns in [('lfc_test_fill','integer','boolean'),('lfc_test_read','integer','boolean'),
                ('lfc_test_limit','integer','void'),('lfc_test_access_stage','integer,integer','void'),
                ('lfc_test_access_worker','','integer'),('lfc_test_allocation_fault','integer','void'),
                ('lfc_test_allocation_worker','','integer')]:
            c.query(f'CREATE FUNCTION {name}({args}) RETURNS {returns} AS {quote(str(module))},{quote(name)} LANGUAGE C')
        c.query(f"CREATE FUNCTION native_fence(text) RETURNS jsonb AS {quote(str(module))},'neon_dsg_fence_issuer' LANGUAGE C STRICT")
        c.query("CREATE FUNCTION allocation_error(statement text) RETURNS text LANGUAGE plpgsql AS $$ BEGIN "
                "EXECUTE statement; RETURN '00000'; EXCEPTION WHEN query_canceled THEN RETURN SQLSTATE; "
                "WHEN OTHERS THEN RETURN SQLSTATE; END $$")
        c.query('CREATE TABLE allocation_data(i integer PRIMARY KEY, value text); '
                "INSERT INTO allocation_data SELECT i,repeat(md5(i::text),20) FROM generate_series(1,300) i")
        checksum = c.query('SELECT md5(string_agg(value,\'\' ORDER BY i)) FROM allocation_data')

        def state():
            value = json.loads(c.query('SELECT neon.neon_dsg_lfc_state()')[0])
            assert value['requested'] is None and value['disposition'] == 'observed'
            assert value['observed']['release_authorized'] is False
            assert value['observed']['kernel_release_proven'] is False
            return value

        def call(request, observe=False, session=c):
            function = 'neon_dsg_lfc_allocation_status' if observe else 'neon_dsg_lfc_allocate'
            value = json.loads(session.query(f'SELECT neon.{function}({quote(json.dumps(request))})')[0])
            assert value['requested'] == request
            assert value['observed']['release_authorized'] is False
            assert value['observed']['kernel_release_proven'] is False
            return value

        first = state()
        assert first['phase']=='none' and first['observed']['shared_limit_bytes']==str(32<<20)
        instance = {'vm_uid':'lfc-allocation-vm','compute_instance_id':'lfc-allocation-compute',
                    'pg_boot_id':first['observed']['pg_boot_id']}
        key = {'instance':instance,'issuer_epoch':'1','revision':'1','operation_id':{'high':'1','low':'2'}}

        def fence(epoch):
            request = {'protocol_version':1,'instance':instance,'issuer_epoch':str(epoch)}
            value = json.loads(c.query('SELECT native_fence('+quote(json.dumps(request))+')')[0])
            assert value['vm_shrink_permit'] is False
            return value

        assert fence(1)['disposition']=='fenced'
        checks.append('original_pg_boot_and_fence_are_actual_native_facts')

        def request(ordinal,target,epoch=1):
            before = state()['observed']
            parent = json.loads(json.dumps(key))
            parent['issuer_epoch'] = str(epoch)
            return {'protocol_version':1,'key':parent,'step_ordinal':str(ordinal),
                'expected_capacity_generation':before['capacity_generation'],
                'expected_lfc_generation':before['lfc_generation'],'expected_lfc_sequence':before['lfc_sequence'],
                'from_limit_bytes':before['shared_limit_bytes'],'to_limit_bytes':str(target<<20),
                'allocation_plan_sha256':'a'*64,'budget_commitment_id':'original-allocation-budget',
                'deadline_unix_ms':str(int(time.time()*1000)+30000)}

        writer = Session(pg/'bin/psql',socket,port)
        sessions.append(writer)
        writer_pid = int(writer.query('SELECT pg_backend_pid()')[0])
        assert writer.query('SELECT lfc_test_fill(64)')==['t']
        c.query('SELECT lfc_test_access_stage(1,1)')
        writer.send('SELECT lfc_test_read(64)')
        for _ in range(400):
            if c.query('SELECT lfc_test_access_worker()')==[str(writer_pid)]: break
            time.sleep(0.01)
        else: raise AssertionError('original LFC reader did not enter actual I/O scope')
        close = request(3,0)
        close['deadline_unix_ms'] = str(int(time.time()*1000)+2000)
        closed = call(close)
        assert closed['disposition']=='applied' and closed['original']==close
        assert closed['observed']['shared_limit_bytes']=='0'
        assert closed['observed']['synchronous_io_scopes']=='1'
        assert closed['observed']['descriptor_references']=='1'
        checks.append('actual_original_io_and_fd_remain_accounted_after_controlled_close')
        c.query('SELECT lfc_test_access_stage(0,0)')
        assert writer.result()==['f']
        drained = call(close,True)
        assert drained['observed']['synchronous_operations']=='0'
        assert drained['observed']['synchronous_io_scopes']=='0'
        assert drained['observed']['descriptor_references']=='0'
        checks.append('original_control_receipt_reads_real_synchronous_exit_without_claiming_physical_release')
        time.sleep(2.05)
        assert call(close)['disposition']=='replayed'
        checks.append('expired_identical_substep_replays_original_without_new_side_effects')
        changed = json.loads(json.dumps(close)); changed['to_limit_bytes']=str(16<<20)
        conflict = call(changed)
        assert conflict['disposition']=='conflict' and conflict['original']==close
        assert conflict['observed']['shared_limit_bytes']=='0'
        checks.append('same_parent_key_and_ordinal_cannot_change_intent')

        opened = request(5,16)
        assert call(opened)['disposition']=='applied'
        c.query('SELECT lfc_test_limit(0)')
        assert state()['observed']['shared_limit_bytes']==str(16<<20)
        checks.append('controlled_mode_excludes_legacy_guc_writer')
        c.query('SELECT lfc_test_limit(32)')
        assert state()['observed']['shared_limit_bytes']==str(16<<20)
        checks.append('same_parent_higher_ordinal_can_reenable_exact_target')

        wrong = request(7,32); wrong['expected_lfc_generation']=str(int(wrong['expected_lfc_generation'])+1)
        assert call(wrong)['disposition']=='rejected'
        wrong = request(8,32); wrong['key']['instance']['vm_uid']='another-vm'
        assert c.query('SELECT allocation_error('+quote('SELECT neon.neon_dsg_lfc_allocate('+quote(json.dumps(wrong))+')')+')')==['22023']
        checks.append('wrong_cache_generation_and_instance_do_not_execute')
        missing = request(9,32); del missing['expected_lfc_generation']
        assert c.query('SELECT allocation_error('+quote('SELECT neon.neon_dsg_lfc_allocate('+quote(json.dumps(missing))+')')+')')!=['00000']
        duplicate = json.dumps(request(9,32))[:-1]+',"step_ordinal":"9"}'
        assert c.query('SELECT allocation_error('+quote('SELECT neon.neon_dsg_lfc_allocate('+quote(duplicate)+')')+')')!=['00000']
        checks.append('native_raw_parser_rejects_missing_zero_field_and_duplicate_key')

        c.query('CREATE ROLE allocation_tenant LOGIN')
        for signature in ['neon_dsg_lfc_allocate(text)','neon_dsg_lfc_allocation_status(text)','neon_dsg_lfc_state()']:
            assert c.query('SELECT has_function_privilege(\'allocation_tenant\','+quote('neon.'+signature)+",'EXECUTE')")==['f']
        c.query(f"CREATE FUNCTION unsafe_allocation_alias(text) RETURNS jsonb AS {quote(str(module))},"
                "'neon_dsg_lfc_allocate' LANGUAGE C STRICT SECURITY DEFINER")
        tenant = Session(pg/'bin/psql',socket,port,user='allocation_tenant')
        sessions.append(tenant)
        payload = request(9,32)
        assert tenant.query('SELECT allocation_error('+quote('SELECT unsafe_allocation_alias('+quote(json.dumps(payload))+')')+')')==['42501']
        checks.append('actual_catalog_acl_and_session_check_survive_security_definer_alias')

        hold = request(10,0)
        c.query('SELECT lfc_test_allocation_fault(2)')
        writer.send('SELECT neon.neon_dsg_lfc_allocate('+quote(json.dumps(hold))+')')
        for _ in range(400):
            if c.query('SELECT lfc_test_allocation_worker()')==[str(writer_pid)]: break
            time.sleep(0.01)
        else: raise AssertionError('original allocator did not enter dispatch boundary')
        assert fence(2)['disposition']=='pending'
        assert state()['phase']=='unconfirmed'
        c.query('SELECT lfc_test_allocation_fault(0)')
        settled = json.loads(writer.result()[0])
        assert settled['disposition']=='applied' and settled['original']==hold
        assert fence(2)['disposition']=='fenced'
        checks.append('pg_fenced_waits_for_original_lfc_executor_to_exit')
        stale = request(12,16,epoch=1)
        assert call(stale)['disposition']=='stale'
        successor = request(1,32,epoch=2)
        assert call(successor)['disposition']=='applied'
        checks.append('old_owner_cannot_start_new_substep_after_native_takeover')

        failing = request(2,16,epoch=2)
        c.query('SELECT lfc_test_allocation_fault(1)')
        assert c.query('SELECT allocation_error('+quote('SELECT neon.neon_dsg_lfc_allocate('+quote(json.dumps(failing))+')')+')')==['XX000']
        c.query('SELECT lfc_test_allocation_fault(0)')
        unknown = call(failing,True)
        assert unknown['phase']=='unconfirmed' and unknown['original']==failing
        assert unknown['observed']['shared_limit_bytes']==str(32<<20)
        assert call(failing)['disposition']=='unconfirmed'
        assert call(request(3,0,epoch=2))['disposition']=='busy'
        assert state()['original']==failing
        checks.append('error_after_publication_preserves_original_unknown_without_retry_or_supersession')
        assert fence(3)['disposition']=='fenced'
        assert call(request(1,0,epoch=3))['disposition']=='busy'
        checks.append('new_owner_cannot_clear_unknown_lfc_resources')
        c.query("ALTER EXTENSION lfc_allocation_probe UPDATE TO '1.20'")
        assert c.query("SELECT to_regprocedure('neon.neon_dsg_lfc_state()') IS NULL")==['t']
        c.query("ALTER EXTENSION lfc_allocation_probe UPDATE TO '1.21'")
        assert state()['original']==failing
        checks.append('catalog_upgrade_downgrade_does_not_clear_native_control_record')
        assert checksum==c.query('SELECT md5(string_agg(value,\'\' ORDER BY i)) FROM allocation_data')
        checks.append('actual_sql_rows_survive_control_and_takeover_paths')
        result = {'major':major,'status':'PASS','checks':checks,
                  'scope':'actual isolated PG/LFC/issuer execution; no Pageserver, Root normal or Host qualification'}
        (root/f'evidence/{fixture.name}-pg{major}.json').write_text(json.dumps(result,indent=2)+'\n')
        print(json.dumps(result),flush=True)
    finally:
        for session in reversed(sessions):
            if session.process.poll() is None: session.close()
        if started:
            subprocess.run([*as_user,str(pg/'bin/pg_ctl'),'-D',str(data),'-m','fast','-w','-t','60','stop'],env=env,check=True)


if __name__=='__main__':
    root = Path(sys.argv[1]).resolve()
    fixture = Path(sys.argv[2]).resolve()
    assert fixture.name.startswith('dsga403-b2-native-') and not fixture.exists()
    fixture.mkdir(mode=0o755)
    fixture.chmod(0o755)
    for major in (17,18): run(root,fixture,major)
