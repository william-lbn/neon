"""实际 communicator + 原 LFC/动态 Worker；Page API 仅生成夹具响应，不访问远端。"""
import json
import time
from lfc_task_component import quote, task_receipt


def run_comm_checks(controller, Session, pg, socket, port):
    actor = Session(pg / 'bin/psql', socket, port)
    checks = []

    def wait_until(predicate):
        for _ in range(400):
            if predicate():
                return
            time.sleep(0.01)
        raise AssertionError('original communicator/worker did not settle')

    def reset_cache():
        controller.query('SELECT lfc_test_limit(0)')
        wait_until(lambda: controller.state()['descriptor_drain']['references'] == '0')
        controller.query('SELECT lfc_test_limit(32)')

    def state():
        return json.loads(actor.query('SELECT lfc_test_comm_state()')[0])

    def empty():
        v = state()
        assert v['inflight'] == v['buffered'] == 0 and v['unused'] == v['slots'], v

    def register(block):
        actor.query(f'SELECT lfc_test_comm_register({block})')

    def receive(block, expected):
        assert actor.query(f'SELECT lfc_test_comm_receive({block})') == [expected]

    try:
        reset_cache()
        controller.query('SELECT lfc_test_network_mode(3)')
        register(200)
        receive(200, 't')
        assert actor.query('SELECT lfc_test_read(200)') == ['t']
        empty()
        checks.append('actual_communicator_valid_page_installs_exact_vfs_bytes')

        reset_cache()
        controller.query('SELECT lfc_test_network_mode(1)')
        register(201)
        receive(201, 'f')
        assert actor.query('SELECT lfc_test_read(201)') == ['f']
        empty()
        checks.append('actual_error_response_is_processed_without_false_loaded_page')

        reset_cache()
        controller.query('SELECT lfc_test_network_mode(4)')
        register(202)
        receive(202, 'f')
        empty()
        checks.append('actual_disconnect_does_not_consume_missing_original_slot')

        reset_cache()
        controller.query('SELECT lfc_test_network_mode(3)')
        controller.query('SELECT lfc_test_limit(0)')
        register(203)
        receive(203, 'f')
        empty()
        assert controller.state()['descriptor_drain']['references'] == '0'
        checks.append('valid_response_with_disabled_cache_is_not_loaded')

        reset_cache()
        controller.query('SELECT lfc_test_network_mode(3)')
        register(204)
        register(205)
        receive(205, 't')
        receive(204, 't')
        empty()
        checks.append('actual_out_of_order_consumption_keeps_original_page_identity')

        reset_cache()
        register(206)
        actor.query('SELECT lfc_test_comm_fault(1)')
        receive(206, 'f')  # 原 index 已退役，不能沿旧 hash entry 指针读后继。
        assert state()['buffered'] == 1
        receive(206, 't')
        empty()
        checks.append('actual_hash_and_ring_resize_preserves_current_slot')

        reset_cache()
        register(208)
        slots = state()['slots']
        actor.query('SELECT lfc_test_comm_fault(2)')
        receive(208, 'f')
        assert state()['buffered'] == 1
        receive(208 + slots, 't')
        empty()
        checks.append('reused_physical_slot_does_not_borrow_successor_or_free_it')

        reset_cache()
        controller.query('SELECT lfc_test_network_mode(3)')
        ticket = actor.query('SELECT neon.begin_prewarm_task()')[0]
        value = json.loads(actor.query(f'SELECT task_run_result({quote(ticket)},2)')[0])
        assert value['sqlstate'] == '00000', value
        value = value['receipt']
        assert value['state'] == 'stopped' and value['quiescent'] is True, value
        assert value['counters']['prewarmed_pages'] == 7 and value['counters']['skipped_pages'] == 0, value
        for block in [4, 7, 8, 13, 24, 31, 35]:
            assert controller.query(f'SELECT lfc_test_read({block})') == ['t']
        checks.append('real_original_workers_communicator_and_lfc_publish_loaded_pages')

        reset_cache()
        controller.query('SELECT lfc_test_network_mode(1)')
        ticket = actor.query('SELECT neon.begin_prewarm_task()')[0]
        value = json.loads(actor.query(f'SELECT task_run_result({quote(ticket)},2)')[0])
        assert value['sqlstate'] == '00000', value
        value = value['receipt']
        assert value['state'] == 'stopped' and value['quiescent'] is True, value
        assert value['counters']['prewarmed_pages'] == 0 and value['counters']['skipped_pages'] == 7, value
        checks.append('real_original_workers_do_not_count_error_responses_as_loaded')

        for target, reenable in [(0, False), (0, True), (16, False), (48, False)]:
            reset_cache()
            controller.query('SELECT lfc_test_network_mode(2)')
            ticket = actor.query('SELECT neon.begin_prewarm_task()')[0]
            actor.send(f'SELECT task_run_result({quote(ticket)},1)')
            wait_until(lambda: controller.query('SELECT lfc_test_network_requests()') != ['0'])
            controller.query(f'SELECT lfc_test_limit({target})')
            if reenable:
                controller.query('SELECT lfc_test_limit(32)')
            assert json.loads(actor.result()[0]) == {'sqlstate': '57014'}
            value = task_receipt(controller, ticket)
            assert value['state'] == 'stopped' and value['quiescent'] is True, value
            assert value['counters']['prewarmed_pages'] == value['counters']['skipped_pages'] == 0, value
            assert controller.state()['prewarm_active'] is False
            assert actor.query('SELECT lfc_test_read(4)') == ['f']
            checks.append(f'original_cache_target_{target}_cancels_waiting_worker_reenable_{reenable}')
        return checks
    finally:
        controller.query('SELECT lfc_test_network_mode(1)')
        actor.close()
