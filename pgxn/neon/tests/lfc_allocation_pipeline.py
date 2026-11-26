"""生产 Go/Rust/SQL C 运输组件，明确独立于 Root 物理释放和集群验收。"""
from pathlib import Path
import json,os,shlex,shutil,subprocess,sys,time
from lfc_pg_component import Session
from lfc_task_component import quote

def run(root, fixture, test_binary, major, evidence):
    source=Path(__file__).resolve().parent.parent
    installed=Path(os.environ[f'NEON_TEST_PG_PREFIX_{major}']).resolve()
    pg=fixture/f'pg{major}'
    shutil.copytree(installed,pg)
    build=fixture/f'build{major}';build.mkdir()
    original_bin=Path(subprocess.check_output([installed/'bin/pg_config','--bindir'],text=True).strip())
    original_lib=Path(subprocess.check_output([installed/'bin/pg_config','--pkglibdir'],text=True).strip())
    library=pg/original_lib.relative_to(original_bin.parent)/'neon.so'
    library.parent.mkdir(exist_ok=True,parents=True)
    flags=[]
    for option in ('--cppflags','--cflags'):
        flags+=shlex.split(subprocess.check_output([installed/'bin/pg_config',option],text=True))
    flags+=['-fPIC','-Werror=implicit-function-declaration','-DNEON_LFC_REAL_COMMUNICATOR',
            '-DNEON_LFC_PREWARM_LIBRARY="'+str(library)+'"',
            '-I'+str(installed/'include/postgresql/server'),'-I'+str(installed/'include'),'-I'+str(source)]
    objects=[]
    for name in ('tests/lfc_pg_probe.c','hll.c','neon_utils.c','dsg_control.c'):
        target=build/(Path(name).stem+'.o')
        subprocess.run(['cc',*flags,'-c',str(source/name),'-o',str(target)],check=True)
        objects.append(str(target))
    subprocess.run(['cc','-shared',*objects,'-lcurl','-lm','-o',str(library)],check=True)
    library.chmod(0o644)
    extension=pg/'share/postgresql/extension'
    (extension/'neon.control').write_text("default_version='1.21'\nrelocatable=true\nmodule_pathname='$libdir/neon'\n")
    baseline='-- Explicit minimal native test catalog; not a full product installation.\n'
    for name,arguments in [('neon_dsg_capabilities',''),('neon_dsg_memory_status',''),
         ('neon_dsg_request_resize','text'),('neon_dsg_resize_status','text'),
         ('neon_dsg_cancel_resize','text'),('neon_dsg_fence_issuer','text')]:
        baseline+=f"CREATE FUNCTION {name}({arguments}) RETURNS jsonb AS '$libdir/neon','{name}' LANGUAGE C VOLATILE PARALLEL UNSAFE;\nREVOKE ALL ON FUNCTION {name}({arguments}) FROM PUBLIC;\n"
    baseline+="CREATE FUNCTION neon_dsg_shared_cost() RETURNS jsonb AS '$libdir/neon','neon_dsg_shared_cost' LANGUAGE C STRICT VOLATILE PARALLEL UNSAFE; REVOKE ALL ON FUNCTION neon_dsg_shared_cost() FROM PUBLIC;\n"
    (extension/'neon--1.20.sql').write_text(baseline)
    (extension/'neon--1.20--1.21.sql').write_bytes((source/'neon--1.20--1.21.sql').read_bytes())
    socket=fixture/f'socket{major}';socket.mkdir()
    data=fixture/f'data{major}';data.mkdir(mode=0o700)
    subprocess.run(['chown','-R','65534:65534',str(pg),str(socket),str(data)],check=True)
    as_user=['runuser','--user','nobody','--']
    env={k:v for k,v in os.environ.items() if not k.startswith('NEON_DSG')}
    if major==18:env['NEON_DSGA_PG18_NATIVE_ARRAYS']='test-v1:8192'
    subprocess.run([*as_user,str(pg/'bin/initdb'),'-D',str(data),'-A','trust','-U','dsga_unit','--no-sync'],env=env,check=True)
    port=48000+major
    with (data/'postgresql.conf').open('a') as config:
        config.write(f"\nlisten_addresses=''\nunix_socket_directories='{socket}'\nport={port}\n"
            "shared_preload_libraries='neon'\nshared_buffers='8MB'\nenable_dynamic_shared_buffers=on\nmax_shared_buffers='64MB'\n"
            "neon.dsg_vm_uid='lfc-allocation-vm'\nneon.dsg_compute_instance_id='lfc-allocation-compute'\n"
            "neon.max_file_cache_size='64MB'\nneon.file_cache_size_limit='32MB'\n")
    started=False;session=None;server=None
    try:
        subprocess.run([*as_user,str(pg/'bin/pg_ctl'),'-D',str(data),'-l',str(data/'server.log'),'-w','-t','30','start'],env=env,check=True)
        started=True
        session=Session(pg/'bin/psql',socket,port)
        session.query("CREATE SCHEMA neon; CREATE EXTENSION neon SCHEMA neon VERSION '1.20'; ALTER EXTENSION neon UPDATE TO '1.21'")
        ready=evidence/f'{fixture.name}-ready-pg{major}.json'
        done=evidence/f'{fixture.name}-done-pg{major}.txt'
        configuration=evidence/f'{fixture.name}-config-pg{major}.json'
        configuration.write_text(json.dumps({'socket':str(socket),'port':port,'major':str(major),'ready':str(ready),'done':str(done)}))
        configuration.chmod(0o600)
        server_env=dict(env,NEON_DSG_LFC_PIPELINE=str(configuration))
        with (evidence/f'rust-server-pg{major}.log').open('w') as server_log:
            server=subprocess.Popen([str(test_binary),'--ignored','--exact',
               'http::routes::dsg::cache_allocation_pipeline::native_go_http_sql_pipeline_server','--nocapture'],
               cwd=source.parents[1],env=server_env,stdout=server_log,stderr=subprocess.STDOUT)
            deadline=time.monotonic()+40
            while not ready.exists():
                assert server.poll() is None,'production Rust fixture exited before readiness'
                assert time.monotonic()<deadline,'production Rust fixture readiness timeout'
                time.sleep(.05)
            go_env=dict(env,NEON_DSG_LFC_PIPELINE_READY=str(ready),NEON_DSG_LFC_PIPELINE_DONE=str(done))
            with (evidence/f'go-client-pg{major}.log').open('w') as log:
                subprocess.run([os.environ.get('NEON_TEST_GO','go'),'test','-count=1','-timeout=120s',
                     './pkg/dsga/compute','-run','^TestNativeGoRustSQLLFCAllocation$','-v'],cwd=root/'autoscaling',
                     env=go_env,stdout=log,stderr=subprocess.STDOUT,check=True)
            assert server.wait(timeout=15)==0,'Rust production fixture failed'
        assert done.read_text()=='PASS\n'
        result={'major':major,'status':'PASS','chain':['production Go Client','TLS verification transport bridge',
            'production Rust Router and JWT authorization','original DsgSqlClient execution/observer','actual native SQL C'],
            'provider_cost_api1_actual_sql_snapshot_unknowns':'PASS','high_uint64_full_intent':'PASS','canonical_pg_context_sha256':'PASS','same_parent_ordinals_and_replay':'PASS',
            'scope':'isolated native transport; no Root physical release, Pageserver, full product catalog or cluster qualification'}
        (evidence/f'result-pg{major}.json').write_text(json.dumps(result,indent=2)+'\n')
        print(json.dumps(result),flush=True)
    finally:
        if server is not None and server.poll() is None:
            server.terminate()
            try:server.wait(timeout=10)
            except subprocess.TimeoutExpired:server.kill();server.wait(timeout=10)
        if session is not None and session.process.poll() is None:session.close()
        if started:subprocess.run([*as_user,str(pg/'bin/pg_ctl'),'-D',str(data),'-m','fast','-w','-t','60','stop'],env=env,check=True)

if __name__=='__main__':
    root=Path(sys.argv[1]).resolve();fixture=Path(sys.argv[2]).resolve();test_binary=Path(sys.argv[3]).resolve()
    assert fixture.name.startswith('dsga403-b2-pipeline-') and not fixture.exists()
    fixture.mkdir(mode=0o755)
    fixture.chmod(0o755)
    evidence=Path(sys.argv[4]).resolve();assert not evidence.exists();evidence.mkdir(mode=0o700)
    for major in (17,18):run(root,fixture,test_binary,major,evidence)
