"""在真实 Backend/文件中验证关闭、同步 I/O 与原 ResourceOwner 清理。"""
import time
import os
import json
from pathlib import Path


def run_access_checks(controller, writer, Session, pg, socket, port):
    checks = []
    reader = Session(pg / 'bin/psql', socket, port)
    controller.query("CREATE FUNCTION access_result(op integer, block integer) RETURNS text "
                     "LANGUAGE plpgsql AS $$ BEGIN "
                     "IF op=1 THEN PERFORM lfc_test_read(block); "
                     "ELSIF op=2 THEN PERFORM lfc_test_fill(block); "
                     "ELSE PERFORM lfc_test_prefetch(block); END IF; RETURN '00000'; "
                     "EXCEPTION WHEN query_canceled THEN RETURN SQLSTATE; "
                     "WHEN OTHERS THEN RETURN SQLSTATE; END $$")

    def await_state(operations, io, drained=False):
        for _ in range(300):
            state = controller.state()
            access = state['synchronous_drain']
            assert access['tracking_complete'] is True
            assert access['kernel_writeback_proven'] is False
            assert access['release_authorized'] is False
            if (access['operations'] == str(operations) and access['io_scopes'] == str(io)
                    and (not drained or access['status'] == 'drained')):
                return state
            time.sleep(0.01)
        raise AssertionError(('LFC activity did not settle', operations, io, state))

    def wait_worker(pid):
        for _ in range(300):
            if controller.query('SELECT lfc_test_access_worker()') == [str(pid)]:
                return
            time.sleep(0.01)
        raise AssertionError('original LFC backend did not reach injection')

    def reset():
        controller.query('SELECT lfc_test_access_stage(0,0)')
        controller.query('SELECT lfc_test_limit(32)')

    writer_pid = int(writer.query('SELECT pg_backend_pid()')[0])
    reader_pid = int(reader.query('SELECT pg_backend_pid()')[0])
    try:
        for stage, name in [(1, 'read'), (2, 'write'), (3, 'prefetch')]:
            reset()
            block = 64 + stage
            if stage == 1:
                assert writer.query(f'SELECT lfc_test_fill({block})') == ['t']
            controller.query(f'SELECT lfc_test_access_stage({stage},1)')
            function = {1: 'read', 2: 'fill', 3: 'prefetch'}[stage]
            writer.send(f'SELECT lfc_test_{function}({block})')
            wait_worker(writer_pid)
            await_state(1, 1)
            controller.query('SELECT lfc_test_limit(0)')
            pending = await_state(1, 1)
            assert pending['enabled'] is False
            assert pending['pinned_chunks'] == 0
            assert pending['descriptor_drain']['references'] == '1'
            assert pending['synchronous_drain']['status'] == 'pending'
            # 通知和新空路径不能替代旧代同步调用的真实返回。
            time.sleep(0.04)
            assert await_state(1, 1)['synchronous_drain']['status'] == 'pending'
            controller.query('SELECT lfc_test_access_stage(0,0)')
            assert writer.result() == ['f']
            drained = await_state(0, 0, drained=True)
            assert drained['synchronous_drain']['status'] == 'drained'
            checks.append(name + '_old_io_survives_close_until_actual_return')

        reset()
        controller.query('SELECT lfc_test_access_stage(2,4)')
        writer.send('SELECT lfc_test_fill(80)')
        wait_worker(writer_pid)
        controller.query('SELECT lfc_test_limit(0)')
        old_generation = await_state(1, 1)['generation']
        controller.query('SELECT lfc_test_limit(32)')
        assert reader.query('SELECT lfc_test_fill(81)') == ['t']
        assert reader.query('SELECT lfc_test_read(81)') == ['t']
        assert await_state(1, 1)['generation'] == old_generation
        controller.query('SELECT lfc_test_access_stage(0,0)')
        assert writer.result() == ['f']
        await_state(0, 0)
        assert reader.query('SELECT lfc_test_read(81)') == ['t']
        assert writer.query('SELECT lfc_test_fill(82)') == ['t']
        checks.append('reenable_does_not_replace_descriptor_of_nested_old_access')

        reset()
        controller.query('SELECT lfc_test_access_stage(2,1)')
        writer.send('SELECT lfc_test_fill(96)')
        wait_worker(writer_pid)
        reader.send('SELECT access_result(1,96)')
        await_state(2, 1)  # 真实 PENDING/CV 等待者，尚未进入 read syscall。
        assert controller.query(f'SELECT pg_cancel_backend({reader_pid})') == ['t']
        assert reader.result() == ['57014']
        waiting_writer = await_state(1, 1)
        assert waiting_writer['enabled'] is False
        assert waiting_writer['last_reclaim']['trigger'] == 'aborted_access'
        assert waiting_writer['synchronous_drain']['status'] == 'pending'
        controller.query('SELECT lfc_test_access_stage(0,0)')
        assert writer.result() == ['f']
        assert await_state(0, 0, drained=True)['synchronous_drain']['status'] == 'drained'
        checks.append('cancelled_cv_waiter_releases_only_original_owner_after_invalidation')

        for stage in [1, 2, 3]:
            reset()
            block = 112 + stage
            if stage == 1:
                assert writer.query(f'SELECT lfc_test_fill({block})') == ['t']
            controller.query(f'SELECT lfc_test_access_stage({stage},2)')
            assert writer.query(f'SELECT access_result({stage},{block})') == ['XX000']
            failed = await_state(0, 0, drained=True)
            assert failed['enabled'] is False
            assert failed['synchronous_drain']['status'] == 'drained'
            checks.append(f'error_unwinds_original_owner_stage_{stage}')

        reset()
        victim = Session(pg / 'bin/psql', socket, port)
        victim_pid = int(victim.query('SELECT pg_backend_pid()')[0])
        controller.query('SELECT lfc_test_access_stage(2,1)')
        victim.send('SELECT lfc_test_fill(128)')
        wait_worker(victim_pid)
        await_state(1, 1)
        assert controller.query(f'SELECT pg_terminate_backend({victim_pid},3000)') == ['t']
        victim.process.wait(timeout=5)
        assert victim.process.returncode != 0
        assert await_state(0, 0, drained=True)['synchronous_drain']['status'] == 'drained'
        checks.append('fatal_backend_exit_cleans_original_sync_scopes')

        reset()
        for block in range(160, 208):
            assert writer.query(f'SELECT lfc_test_fill({block})') == ['t']
            assert writer.query(f'SELECT lfc_test_read({block})') == ['t']
        await_state(0, 0)
        checks.append('successive_resource_owners_reuse_bounded_slots_without_leak')

        reset()
        controller.query('SELECT lfc_test_access_stage(2,1)')
        writer.send('SELECT lfc_test_fill(224)')
        wait_worker(writer_pid)
        controller.query('SELECT lfc_test_limit(0)')
        await_state(1, 1)
        # 让真实 pwritev 返回，再保持原 scope，检查已 unlink 的原文件字节。
        controller.query('SELECT lfc_test_access_stage(4,1)')
        wait_worker(writer_pid)
        assert Path(f'/proc/{writer_pid}/exe').resolve() == pg / 'bin/postgres'
        expected = str(pg.parent / ('data' + pg.name[2:]) / 'file.cache') + ' (deleted)'
        old_fds = []
        for fd in Path(f'/proc/{writer_pid}/fd').iterdir():
            try:
                if os.readlink(fd) == expected:
                    old_fds.append(fd)
            except FileNotFoundError:
                pass  # 与目标旧文件无关的瞬时描述符可独立退出。
        assert len(old_fds) == 1
        assert old_fds[0].stat().st_nlink == 0 and old_fds[0].stat().st_blocks > 0
        with old_fds[0].open('rb') as original:
            assert bytes([225]) * 8192 in original.read(4 * 1024 * 1024)
        assert await_state(1, 1)['synchronous_drain']['status'] == 'pending'
        controller.query('SELECT lfc_test_access_stage(0,0)')
        assert writer.result() == ['f']
        assert await_state(0, 0, drained=True)['synchronous_drain']['status'] == 'drained'
        checks.append('actual_old_inode_write_bytes_before_scope_retirement')

        reset()
        assert writer.query('SELECT lfc_test_prefetch(236)') == ['t']
        assert reader.query('SELECT lfc_test_read(236)') == ['t']
        assert writer.query('SELECT lfc_test_prefetch(236)') == ['f']
        await_state(0, 0)
        checks.append('prefetch_reports_only_actual_original_generation_installation')

        for stage in [1, 2, 3]:
            reset()
            block = 240 + stage * 2
            assert writer.query(f'SELECT lfc_test_fill({block})') == ['t']
            log = pg.parent / ('data' + pg.name[2:]) / 'server.log'
            old_log_size = log.stat().st_size
            writer.query(f'SELECT lfc_test_fd_access({1 if stage == 1 else 0})')
            function = {1: 'read', 2: 'fill', 3: 'prefetch'}[stage]
            assert writer.query(f'SELECT lfc_test_{function}({block if stage == 1 else block + 1})') == ['f']
            assert await_state(0, 0, drained=True)['enabled'] is False
            with log.open() as output:
                output.seek(old_log_size)
                messages = output.read()
            assert 'Bad file descriptor' in messages, messages
            checks.append(f'real_syscall_failure_settles_scope_and_preserves_errno_stage_{stage}')
        return checks
    finally:
        controller.query('SELECT lfc_test_access_stage(0,0)')
        reader.close()


def run_generation_exhaustion(controller, Session, pg, socket, port):
    controller.query('SELECT lfc_test_limit(0)')
    for _ in range(100):
        if controller.state()['descriptor_drain']['references'] == '0':
            break
        time.sleep(0.01)
    controller.query('SELECT lfc_test_limit(32); SELECT lfc_test_close()')
    actor = Session(pg / 'bin/psql', socket, port)
    try:
        pid = int(actor.query('SELECT pg_backend_pid()')[0])
        assert actor.query('SELECT lfc_test_fill(232)') == ['t']
        actor.query('SELECT lfc_test_generation_max()')
        controller.query('SELECT lfc_test_access_stage(2,1)')
        actor.send('SELECT lfc_test_fill(233)')
        for _ in range(300):
            if controller.query('SELECT lfc_test_access_worker()') == [str(pid)]:
                break
            time.sleep(0.01)
        else:
            raise AssertionError('original exhausted generation did not reach I/O scope')
        controller.query('SELECT lfc_test_limit(0)')
        state = json.loads(controller.query('SELECT lfc_state()')[0])
        assert state['generation'] == str(2**64 - 1)
        assert state['sequence_exhausted'] is True
        assert state['synchronous_drain']['operations'] == '1'
        controller.query('SELECT lfc_test_access_stage(0,0)')
        assert actor.result() == ['f']
        controller.query('SELECT lfc_test_limit(32)')
        state = json.loads(controller.query('SELECT lfc_state()')[0])
        assert state['enabled'] is False and state['available'] is False
        assert state['synchronous_drain']['operations'] == '0'
        assert state['synchronous_drain']['io_scopes'] == '0'
        assert state['synchronous_drain']['status'] == 'unknown'
        assert actor.query('SELECT lfc_test_fill(234)') == ['f']
        return ['exhausted_generation_closes_live_io_without_wrap_or_reenable']
    finally:
        controller.query('SELECT lfc_test_access_stage(0,0)')
        actor.close()
