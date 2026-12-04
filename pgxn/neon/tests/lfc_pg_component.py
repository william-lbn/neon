"""真实 PG17/18 组件驱动。测试模块不进入发行；不使用集群或旧业务镜像。"""
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import subprocess
import sys
import time
from lfc_task_component import run_reservation_exit_checks, run_task_checks, task_receipt, quote
from lfc_access_component import run_access_checks, run_generation_exhaustion
from lfc_comm_component import run_comm_checks


class Session:
    def __init__(self, psql, socket, port, database='postgres', user='dsga_unit'):
        self.sequence = 0
        self.process = subprocess.Popen(
            [str(psql), '-X', '-A', '-t', '-q', '-v', 'ON_ERROR_STOP=1',
             '-h', str(socket), '-p', str(port), '-U', user, '-d', database],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

    def query(self, sql):
        self.send(sql)
        return self.result()

    def send(self, sql):
        self.sequence += 1
        self.sentinel = 'component_end_' + str(self.sequence)
        self.process.stdin.write(sql + ';\n\\echo ' + self.sentinel + '\n')
        self.process.stdin.flush()

    def result(self):
        output = []
        for line in self.process.stdout:
            line = line.strip()
            if line == self.sentinel:
                return output
            if line:
                output.append(line)
        raise RuntimeError('psql exited before component assertion: ' + str(self.process.poll()))

    def state(self):
        value = json.loads(self.query('SELECT lfc_state()')[0])
        assert value['release_proven'] is False
        assert value['descriptor_drain']['release_authorized'] is False
        assert value['descriptor_drain']['tracking_complete'] is True
        return value

    def close(self):
        if self.process.poll() is None:
            self.process.stdin.write('\\q\n')
            self.process.stdin.flush()
            self.process.wait(timeout=10)
        assert self.process.returncode == 0


def run(root, native, major, prewarm_readback_only=False, protocol_version=3, reservation_exit_only=False):
    source = Path(__file__).resolve().parent.parent
    original = Path(os.environ[f'NEON_TEST_PG_PREFIX_{major}']).resolve()
    pg = native/f'pg{major}'
    assert not pg.exists(), 'do not overwrite an existing isolated fixture'
    shutil.copytree(original, pg)
    build = native/f'build{major}'
    build.mkdir()
    flags = []
    module = native/f'lfc_probe{major}.so'
    for option in ['--cppflags', '--cflags']:
        flags += shlex.split(subprocess.check_output([original/'bin/pg_config', option], text=True))
    flags += ['-fPIC', '-Werror=implicit-function-declaration', '-DNEON_LFC_REAL_COMMUNICATOR',
              '-DNEON_LFC_PREWARM_LIBRARY="'+str(module)+'"',
              '-I'+str(original/'include/postgresql/server'), '-I'+str(original/'include'),
              '-I'+str(source)]
    objects = []
    for name in ['tests/lfc_pg_probe.c', 'hll.c', 'neon_utils.c', 'dsg_control.c']:
        obj = build/(Path(name).stem+'.o')
        subprocess.run(['cc', *flags, '-c', str(source/name), '-o', str(obj)], check=True)
        objects.append(str(obj))
    subprocess.run(['cc', '-shared', *objects, '-lcurl', '-lm', '-o', str(module)], check=True)
    module.chmod(0o644)
    data = native/f'data{major}'
    socket = native/f'socket{major}'
    socket.mkdir(mode=0o700)
    if os.geteuid() == 0:
        subprocess.run(['chown', '-R', '65534:65534', str(pg), str(socket)], check=True)
    environment = {k: v for k, v in os.environ.items() if not k.startswith('NEON_DSG')}
    as_user = ['runuser', '--user', 'nobody', '--'] if os.geteuid() == 0 else []
    subprocess.run([*as_user, str(pg/'bin/initdb'), '-D', str(data), '-A', 'trust',
                    '-U', 'dsga_unit', '--no-sync'], env=environment, check=True)
    port = 38000 + major
    with (data/'postgresql.conf').open('a') as config:
        config.write(f"\nlisten_addresses=''\nunix_socket_directories='{socket}'\nport={port}\n"
                     f"shared_preload_libraries='{module}'\nshared_buffers='8MB'\n"
                     "neon.max_file_cache_size='64MB'\nneon.file_cache_size_limit='32MB'\n"
                     "autovacuum=off\nmax_connections=10\n")
        config.write("max_worker_processes=2\nmax_logical_replication_workers=0\n"
                     f"neon.protocol_version={protocol_version}\n")
    sessions = []
    started = False
    try:
        subprocess.run([*as_user, str(pg/'bin/pg_ctl'), '-D', str(data), '-l', str(data/'server.log'),
                        '-w', '-t', '30', 'start'], env=environment, check=True)
        started = True
        controller = Session(pg/'bin/psql', socket, port)
        sessions.append(controller)
        for name, arguments, returns in [('lfc_test_fill', 'integer', 'boolean'),
                                          ('lfc_test_read', 'integer', 'boolean'),
                                          ('lfc_test_prefetch', 'integer', 'boolean'),
                                          ('lfc_test_access_stage', 'integer,integer', 'void'),
                                          ('lfc_test_access_worker', '', 'integer'),
                                          ('lfc_test_close', '', 'void'),
                                          ('lfc_test_prior_interrupts', '', 'boolean'),
                                          ('lfc_test_generation_max', '', 'void'),
                                          ('lfc_test_fd_access', 'integer', 'void'),
                                          ('lfc_test_limit', 'integer', 'void'),
                                          ('lfc_test_disabled_prewarm', '', 'void'),
                                          ('lfc_test_open_failure', '', 'boolean'),
                                          ('lfc_test_gate_begin', 'integer', 'void'),
                                          ('lfc_test_grants', 'integer', 'integer'),
                                          ('lfc_test_gate_cancel', '', 'void'),
                                          ('lfc_test_gate_samples', '', 'jsonb'),
                                          ('lfc_test_network_mode', 'integer', 'void'),
                                          ('lfc_test_comm_register', 'integer', 'void'),
                                          ('lfc_test_comm_receive', 'integer', 'boolean'),
                                          ('lfc_test_comm_fault', 'integer', 'void'),
                                          ('lfc_test_comm_state', '', 'jsonb'),
                                          ('lfc_test_network_requests', '', 'integer'),
                                          ('lfc_test_network_worker', '', 'integer'),
                                          ('lfc_test_error_stage', 'integer', 'void'),
                                          ('lfc_test_task_auth', '', 'boolean'),
                                          ('lfc_test_manifest', '', 'bytea'),
                                          ('lfc_test_prewarm', 'integer', 'void')]:
            controller.query(f"CREATE FUNCTION {name}({arguments}) RETURNS {returns} "
                             f"AS '{module}','{name}' LANGUAGE C STRICT")
        controller.query(f"CREATE FUNCTION lfc_state() RETURNS jsonb AS '{module}',"
                         "'neon_lfc_reclaim_state' LANGUAGE C")
        controller.query(f"CREATE FUNCTION lfc_info(OUT total_pages integer, OUT prewarmed_pages integer, "
                         f"OUT skipped_pages integer, OUT active_workers integer) RETURNS record AS '{module}',"
                         "'get_prewarm_info' LANGUAGE C")
        controller.query("CREATE FUNCTION prewarm_result(workers integer) RETURNS text LANGUAGE plpgsql AS $$ "
                         "BEGIN PERFORM lfc_test_prewarm(workers); RETURN '00000'; "
                         "EXCEPTION WHEN query_canceled THEN RETURN SQLSTATE; WHEN OTHERS THEN "
                         "RAISE WARNING '%:%',SQLSTATE,SQLERRM; RETURN SQLSTATE; END $$")
        controller.query("SET statement_timeout='5s'")
        assert controller.query('SELECT lfc_test_task_auth()') == ['t']
        writer = Session(pg/'bin/psql', socket, port)
        reader = Session(pg/'bin/psql', socket, port)
        sessions.extend([writer, reader])
        if reservation_exit_only:
            checks = run_reservation_exit_checks(controller, Session, pg, socket, port, source, module)
            result = {'major': major, 'status': 'PASS', 'checks': checks,
                      'scope': 'native original PG reservation Backend and role-bound exit evidence'}
            (root / f'evidence/{native.name}-pg{major}.json').write_text(json.dumps(result, indent=2) + '\n')
            print(json.dumps(result), flush=True)
            return
        if prewarm_readback_only:
            checks = run_task_checks(controller, writer, Session, pg, socket, port, source, module)
            checks += run_comm_checks(controller, Session, pg, socket, port, protocol_version)
            result = {'major': major, 'status': 'PASS', 'checks': checks,
                      'scope': 'native original PG workers and communicator with local scripted Page API responses'}
            (root / f'evidence/{native.name}-pg{major}.json').write_text(json.dumps(result, indent=2) + '\n')
            print(json.dumps(result), flush=True)
            return
        assert writer.query('SELECT lfc_test_fill(0)') == ['t']
        assert reader.query('SELECT lfc_test_read(0)') == ['t']
        before = controller.state()
        assert before['descriptor_drain']['references'] == '2'
        controller.query('SELECT lfc_test_limit(16)')
        smaller = controller.state()
        assert smaller['generation'] == before['generation']
        assert smaller['descriptor_drain']['status'] == 'not_requested'
        controller.query('SELECT lfc_test_limit(0)')
        disabled = controller.state()
        assert disabled['current_path']['allocated_bytes'] == '0'
        assert disabled['last_reclaim']['unlink_status'] == 'succeeded'
        # 原 barrier 唤醒空闲 Backend，无需新 SQL 或主动断开客户端。
        for _ in range(50):
            drained = controller.state()
            if drained['descriptor_drain']['status'] == 'drained':
                break
            time.sleep(0.02)
        assert drained['descriptor_drain']['references'] == '0'
        assert drained['descriptor_drain']['status'] == 'drained'
        assert drained['synchronous_drain']['status'] == 'drained'
        assert writer.state()['caller_descriptor']['available'] is False
        assert reader.state()['caller_descriptor']['available'] is False
        assert writer.query('SELECT lfc_test_prior_interrupts()') == ['t']
        reader.close()
        controller.query('SELECT lfc_test_disabled_prewarm()')
        assert controller.state()['descriptor_drain']['references'] == '0'
        controller.query('SELECT lfc_test_limit(32)')
        assert writer.query('SELECT lfc_test_fill(1)') == ['t']
        assert writer.query('SELECT lfc_test_read(1)') == ['t']
        restored = controller.state()
        assert restored['enabled'] is True
        assert restored['descriptor_drain']['status'] == 'not_requested'
        access_checks = run_access_checks(controller, writer, Session, pg, socket, port)
        controller.query('SELECT lfc_test_limit(32)')
        # 真实动态 worker，受控预取没有任何网络/页面来源；严格校验分区回包。
        # 稀疏位图跨过空的本 worker chunk 和其他 worker 的非空 chunk。
        assert writer.query('SELECT lfc_test_fill(8)') == ['t']
        assert writer.query('SELECT lfc_test_fill(13)') == ['t']
        task_checks = run_task_checks(controller, writer, Session, pg, socket, port, source, module)
        for count in [1, 2]:
            controller.query('SELECT lfc_test_network_mode(1)')
            outcome = controller.query(f'SELECT prewarm_result({count})')
            assert outcome == ['00000'], (count, outcome)
            assert controller.query('SELECT lfc_test_network_requests()') == ['5']
            assert controller.query('SELECT * FROM lfc_info()') == ['7|0|7|0']
            assert controller.state()['prewarm_active'] is False
        controller_pid = int(controller.query('SELECT pg_backend_pid()')[0])

        def own_dsm_mappings():
            return sorted(line for line in Path(f'/proc/{controller_pid}/maps').read_text().splitlines()
                          if '/dev/shm/PostgreSQL' in line or '/pg_dynshmem/' in line)

        before_dsm = own_dsm_mappings()
        for stage in [1, 2, 3, 4]:
            controller.query(f'SELECT lfc_test_error_stage({stage})')
            assert controller.query('SELECT prewarm_result(2)') == ['XX000']
            assert controller.state()['prewarm_active'] is False
            assert own_dsm_mappings() == before_dsm
            controller.query('SELECT lfc_test_error_stage(0)')
            assert controller.query('SELECT prewarm_result(2)') == ['00000']
        controller.query('SELECT lfc_test_network_mode(0)')
        assert controller.query('SELECT prewarm_result(1)') == ['XX000']
        assert controller.state()['prewarm_active'] is False
        # 两个槽都被可取消等待占据，第三次原生注册必须失败并清理已有 worker。
        controller.query('SELECT lfc_test_network_mode(2)')
        assert controller.query('SELECT prewarm_result(3)') == ['53000']
        assert controller.state()['prewarm_active'] is False
        assert controller.query('SELECT active_workers FROM lfc_info()') == ['0']
        owner = Session(pg/'bin/psql', socket, port)
        sessions.append(owner)
        owner_pid = int(owner.query('SELECT pg_backend_pid()')[0])
        controller.query('SELECT lfc_test_network_mode(2)')
        owner.send('SELECT prewarm_result(1)')
        deadline = time.monotonic() + 5
        while controller.query('SELECT lfc_test_network_requests()') == ['0']:
            assert time.monotonic() < deadline
            time.sleep(0.01)
        cancel_at = time.monotonic()
        assert controller.query(f'SELECT pg_cancel_backend({owner_pid})') == ['t']
        assert owner.result() == ['57014']  # 原取消异常必须传播，不能被 C 等待循环吞掉。
        assert time.monotonic() - cancel_at < 6
        assert controller.query('SELECT active_workers FROM lfc_info()') == ['0']
        assert controller.state()['prewarm_active'] is False
        controller.query('SELECT lfc_test_network_mode(1)')
        assert owner.query('SELECT prewarm_result(2)') == ['00000']
        assert controller.query('SELECT * FROM lfc_info()') == ['7|0|7|0']
        # 原锁内的 open 失败必须返回并禁用缓存，不能重复申请同一把锁挂住。
        assert controller.query('SELECT lfc_test_open_failure()') == ['f']
        assert controller.state()['enabled'] is False
        workers = [Session(pg/'bin/psql', socket, port) for _ in range(4)]
        sessions.extend(workers)
        pids = [int(worker.query('SELECT pg_backend_pid()')[0]) for worker in workers]
        controller.query('SELECT lfc_test_gate_begin(256)')
        for worker in workers:
            worker.send('SELECT lfc_test_grants(8)')
        time.sleep(0.01)
        stopped = []
        try:
            for pid in pids:
                os.kill(pid, signal.SIGSTOP)
                stopped.append(pid)
            time.sleep(0.3)
        finally:
            for pid in stopped:
                os.kill(pid, signal.SIGCONT)
        for worker in workers:
            assert worker.result() == ['8']
        stamps = sorted(json.loads(controller.query('SELECT lfc_test_gate_samples()')[0]))
        assert len(stamps) == 32
        # 聚合限速与暂停恢复：四个后端不能各领完整速率，也不能一起兑现
        # 已过期的未来许可。给单次进程调度抖动保留一页观察容差。
        assert stamps[-1] - stamps[0] >= 31 * 31250 - 2000
        assert max(sum(begin <= value < begin + 20000 for value in stamps)
                   for begin in stamps) <= 2
        controller.query('SELECT lfc_test_gate_begin(8)')
        for worker in workers:
            worker.send('SELECT lfc_test_grants(100)')
        time.sleep(0.05)
        cancel_at = time.monotonic()
        controller.query('SELECT lfc_test_gate_cancel()')
        for worker in workers:
            assert int(worker.result()[0]) < 100
        assert time.monotonic() - cancel_at < 0.8
        controller.query('SELECT lfc_test_gate_begin(512)')
        for worker in workers:
            worker.send('SELECT lfc_test_grants(2)')
        for worker in workers:
            assert worker.result() == ['2']
        assert len(json.loads(controller.query('SELECT lfc_test_gate_samples()')[0])) == 8
        controller.query('SELECT lfc_test_gate_cancel()')
        # FATAL 退出也必须执行原任务清理，而不是遗留 active 到下一次请求。
        controller.query('SELECT lfc_test_limit(32)')
        fatal_owner = Session(pg/'bin/psql', socket, port)
        sessions.append(fatal_owner)
        fatal_pid = int(fatal_owner.query('SELECT pg_backend_pid()')[0])
        controller.query('SELECT lfc_test_network_mode(2)')
        fatal_owner.send('SELECT prewarm_result(1)')
        deadline = time.monotonic() + 5
        while controller.query('SELECT lfc_test_network_requests()') == ['0']:
            assert time.monotonic() < deadline
            time.sleep(0.01)
        assert controller.query(f'SELECT pg_terminate_backend({fatal_pid})') == ['t']
        try:
            fatal_owner.result()
            raise AssertionError('terminated original owner returned success')
        except RuntimeError:
            pass
        fatal_owner.process.wait(timeout=10)
        assert fatal_owner.process.returncode != 0
        deadline = time.monotonic() + 6
        while controller.state()['prewarm_active']:
            assert time.monotonic() < deadline
            time.sleep(0.01)
        controller.query('SELECT lfc_test_network_mode(1)')
        assert owner.query('SELECT prewarm_result(2)') == ['00000']

        # 无法确认 worker 退出时保持原任务。停止的 PID 必须仍属于本夹具
        # 的原 postmaster/二进制，finally 恢复它，绝不遗留 SIGSTOP 进程。
        controller.query('SELECT lfc_test_network_mode(2)')
        retained_ticket = owner.query('SELECT neon.begin_prewarm_task()')[0]
        owner.send(f'SELECT task_run_result({quote(retained_ticket)},1)')
        deadline = time.monotonic() + 5
        while controller.query('SELECT lfc_test_network_requests()') == ['0']:
            assert time.monotonic() < deadline
            time.sleep(0.01)
        worker_pid = int(controller.query('SELECT lfc_test_network_worker()')[0])
        postmaster_pid = int((data/'postmaster.pid').read_text().splitlines()[0])
        stat = Path(f'/proc/{worker_pid}/stat').read_text().rsplit(')', 1)[1].split()
        assert int(stat[1]) == postmaster_pid
        assert Path(f'/proc/{worker_pid}/exe').resolve() == pg/'bin/postgres'
        try:
            os.kill(worker_pid, signal.SIGSTOP)
            # 真实缓存目标变更由原父执行器取消，不依赖客户端再发送取消。
            controller.query('SELECT lfc_test_limit(16)')
            assert json.loads(owner.result()[0]) == {'sqlstate':'57014'}
            assert controller.state()['prewarm_active'] is True
            assert controller.query('SELECT active_workers FROM lfc_info()') == ['1']
            assert controller.query('SELECT prewarm_result(1)') == ['XX000']
            retained = task_receipt(controller, retained_ticket)
            assert retained['state'] == 'retained' and retained['quiescent'] is False
            assert retained['counters']['active_workers'] == 1
            assert task_receipt(controller, retained_ticket, abandon=True) == retained
            assert controller.query("SELECT task_error('SELECT neon.begin_prewarm_task()')") == ['55000']
        finally:
            os.kill(worker_pid, signal.SIGCONT)
        boot = controller.query('SELECT pg_postmaster_start_time()')
        for session in reversed(sessions):
            if session.process.poll() is None:
                session.close()
        sessions.clear()
        subprocess.run([*as_user, str(pg/'bin/pg_ctl'), '-D', str(data), '-m', 'fast',
                        '-w', '-t', '60', 'stop'], env=environment, check=True)
        started = False
        subprocess.run([*as_user, str(pg/'bin/pg_ctl'), '-D', str(data), '-l', str(data/'server.log'),
                        '-w', '-t', '30', 'start'], env=environment, check=True)
        started = True
        controller = Session(pg/'bin/psql', socket, port)
        sessions.append(controller)
        assert controller.query('SELECT pg_postmaster_start_time()') != boot
        assert controller.query('SELECT task_error(' + quote('SELECT neon.get_prewarm_task(' +
                                quote(retained_ticket) + ')') + ')') == ['55000']
        controller.query('SELECT lfc_test_network_mode(1)')
        assert controller.query('SELECT prewarm_result(2)') == ['00000']
        assert controller.state()['prewarm_active'] is False
        comm_checks = run_comm_checks(controller, Session, pg, socket, port)
        access_checks += run_generation_exhaustion(controller, Session, pg, socket, port)
        result = {'major':major, 'status':'PASS', 'checks':[
            'PG core HMAC golden vector, actor/boot key binding and malformed tickets',
            'real cross-backend write/read', 'nonzero shrink', 'idle backend automatic descriptor close',
            'original interrupt callback preserved without recursive LFC lock',
            'no false drain from new empty file', 'real synchronous accesses across generations',
            'disabled prewarm stays closed', 'reenable and exact bytes', 'open failure no lock recursion',
            'four-backend aggregate rate', 'no expired permits burst after SIGSTOP/SIGCONT',
            'shared limiter cancel', 'successor limiter after cancellation',
            'original worker sparse partition and cached pages', 'worker failure is not success',
            'partial registration cleanup', 'SQL cancellation propagates original SQLSTATE',
            'successor task after cancellation', 'FATAL owner cleanup',
            'ERROR before/after DSM allocation and task publication', 'ERROR after original registration',
            'no retained parent DSM VMA after recoverable ERROR',
            'cache target change retains original task when worker exit is unknown',
            'retained task resets only with new boot',
            'retained original ticket cannot be abandoned or superseded',
            'old boot ticket rejected by actual SQL entry'] + task_checks + access_checks + comm_checks,
            'scope':'native PG component; no Pageserver, Guest, normal or Host qualification'}
        (root/f'evidence/{native.name}-pg{major}.json').write_text(json.dumps(result, indent=2)+'\n')
        print(json.dumps(result), flush=True)
    finally:
        for session in reversed(sessions):
            if session.process.poll() is None:
                session.close()
        if started:
            subprocess.run([*as_user, str(pg/'bin/pg_ctl'), '-D', str(data), '-m', 'fast',
                            '-w', '-t', '60', 'stop'], env=environment, check=True)


if __name__ == '__main__':
    root = Path(sys.argv[1]).resolve()
    native = Path(sys.argv[2]).resolve()
    assert root.is_dir() and (root/'evidence').is_dir()
    assert native != root and not native.exists(), 'use a new dedicated fixture root'
    native.mkdir(mode=0o755)
    # nobody 只拥有本测试专用根，不能访问构建/发行任务的其他工作树。
    if os.geteuid() == 0:
        subprocess.run(['chown', '65534:65534', str(native)], check=True)
    for major in [17, 18]:
        run(root, native, major)
