"""真实 PG17/18 组件驱动。测试模块不进入发行；不使用集群或旧业务镜像。"""
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import time


class Session:
    def __init__(self, psql, socket, port):
        self.sequence = 0
        self.process = subprocess.Popen(
            [str(psql), '-X', '-A', '-t', '-q', '-v', 'ON_ERROR_STOP=1',
             '-h', str(socket), '-p', str(port), '-U', 'dsga_unit', '-d', 'postgres'],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

    def query(self, sql):
        self.sequence += 1
        sentinel = 'component_end_' + str(self.sequence)
        self.process.stdin.write(sql + ';\n\\echo ' + sentinel + '\n')
        self.process.stdin.flush()
        output = []
        for line in self.process.stdout:
            line = line.strip()
            if line == sentinel:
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


def run(root, native, major):
    source = Path(__file__).resolve().parent.parent
    original = root/f'headers-pg{major}'
    pg = native/f'pg{major}'
    assert not pg.exists(), 'do not overwrite an existing isolated fixture'
    shutil.copytree(original, pg)
    build = native/f'build{major}'
    build.mkdir()
    flags = []
    for option in ['--cppflags', '--cflags']:
        flags += shlex.split(subprocess.check_output([original/'bin/pg_config', option], text=True))
    flags += ['-fPIC', '-Werror=implicit-function-declaration',
              '-I'+str(original/'include/postgresql/server'), '-I'+str(original/'include'),
              '-I'+str(source)]
    objects = []
    for name in ['tests/lfc_pg_probe.c', 'hll.c', 'neon_utils.c']:
        obj = build/(Path(name).stem+'.o')
        subprocess.run(['cc', *flags, '-c', str(source/name), '-o', str(obj)], check=True)
        objects.append(str(obj))
    module = native/f'lfc_probe{major}.so'
    subprocess.run(['cc', '-shared', *objects, '-lcurl', '-lm', '-o', str(module)], check=True)
    module.chmod(0o644)
    data = native/f'data{major}'
    socket = native/f'socket{major}'
    socket.mkdir(mode=0o700)
    subprocess.run(['chown', '-R', '65534:65534', str(pg), str(socket)], check=True)
    environment = {k: v for k, v in os.environ.items() if not k.startswith('NEON_DSG')}
    as_user = ['runuser', '--user', 'nobody', '--']
    subprocess.run([*as_user, str(pg/'bin/initdb'), '-D', str(data), '-A', 'trust',
                    '-U', 'dsga_unit', '--no-sync'], env=environment, check=True)
    port = 38000 + major
    with (data/'postgresql.conf').open('a') as config:
        config.write(f"\nlisten_addresses=''\nunix_socket_directories='{socket}'\nport={port}\n"
                     f"shared_preload_libraries='{module}'\nshared_buffers='8MB'\n"
                     "neon.max_file_cache_size='64MB'\nneon.file_cache_size_limit='32MB'\n"
                     "autovacuum=off\nmax_connections=10\n")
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
                                          ('lfc_test_close', '', 'void'),
                                          ('lfc_test_limit', 'integer', 'void'),
                                          ('lfc_test_disabled_prewarm', '', 'void'),
                                          ('lfc_test_open_failure', '', 'boolean')]:
            controller.query(f"CREATE FUNCTION {name}({arguments}) RETURNS {returns} "
                             f"AS '{module}','{name}' LANGUAGE C STRICT")
        controller.query(f"CREATE FUNCTION lfc_state() RETURNS jsonb AS '{module}',"
                         "'neon_lfc_reclaim_state' LANGUAGE C")
        controller.query("SET statement_timeout='5s'")
        writer = Session(pg/'bin/psql', socket, port)
        reader = Session(pg/'bin/psql', socket, port)
        sessions.extend([writer, reader])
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
        assert disabled['descriptor_drain']['status'] == 'pending'
        assert disabled['descriptor_drain']['references'] == '2'
        assert disabled['current_path']['allocated_bytes'] == '0'
        assert disabled['last_reclaim']['unlink_status'] == 'succeeded'
        retained = writer.state()
        assert retained['caller_descriptor']['links'] == '0'
        assert retained['caller_descriptor']['inode'] != retained['current_path']['inode']
        writer.query('SELECT lfc_test_close()')
        assert controller.state()['descriptor_drain']['references'] == '1'
        reader.close()  # 真实 PG before_shmem_exit 回调。
        for _ in range(50):
            drained = controller.state()
            if drained['descriptor_drain']['status'] == 'drained':
                break
            time.sleep(0.02)
        assert drained['descriptor_drain']['references'] == '0'
        assert drained['descriptor_drain']['status'] == 'drained'
        controller.query('SELECT lfc_test_disabled_prewarm()')
        assert controller.state()['descriptor_drain']['references'] == '0'
        controller.query('SELECT lfc_test_limit(32)')
        assert writer.query('SELECT lfc_test_fill(1)') == ['t']
        assert writer.query('SELECT lfc_test_read(1)') == ['t']
        restored = controller.state()
        assert restored['enabled'] is True
        assert restored['descriptor_drain']['status'] == 'not_requested'
        # 原锁内的 open 失败必须返回并禁用缓存，不能重复申请同一把锁挂住。
        assert controller.query('SELECT lfc_test_open_failure()') == ['f']
        assert controller.state()['enabled'] is False
        result = {'major':major, 'status':'PASS', 'checks':[
            'real cross-backend write/read', 'nonzero shrink', 'old inode retained after unlink',
            'no false drain from new empty file', 'explicit close', 'PG exit callback',
            'disabled prewarm stays closed', 'reenable and exact bytes', 'open failure no lock recursion'],
            'scope':'native PG component; no Pageserver, Guest, normal or Host qualification'}
        (root/f'evidence/lfc-native-{major}.json').write_text(json.dumps(result, indent=2)+'\n')
        print(json.dumps(result), flush=True)
    finally:
        for session in reversed(sessions):
            if session.process.poll() is None:
                session.close()
        if started:
            subprocess.run([*as_user, str(pg/'bin/pg_ctl'), '-D', str(data), '-m', 'fast',
                            '-w', '-t', '15', 'stop'], env=environment, check=True)


if __name__ == '__main__':
    root = Path(sys.argv[1]).resolve()
    native = Path(sys.argv[2]).resolve()
    assert root.is_dir() and (root/'evidence').is_dir()
    assert native != root and not native.exists(), 'use a new dedicated fixture root'
    native.mkdir(mode=0o755)
    # nobody 只拥有本测试专用根，不能访问构建/发行任务的其他工作树。
    subprocess.run(['chown', '65534:65534', str(native)], check=True)
    for major in [17, 18]:
        run(root, native, major)
