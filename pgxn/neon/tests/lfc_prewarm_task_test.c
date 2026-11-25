/* 原票据状态机边界；签名、DSM 和真实 Worker 另由 PG 组件测试覆盖。 */
#include "../lfc_prewarm_task.h"
#include <assert.h>
#include <stdio.h>
#include <string.h>

static const LfcPrewarmActor owner = {101, 10, 20};

static void
test_reservation_and_original_actor(void)
{
	LfcPrewarmIdentity state = {0}, copy;
	LfcPrewarmActor other = owner;
	assert(lfc_task_reserve(&state, owner, 100, 50) == LFC_TASK_ACCEPTED);
	assert(state.sequence == 1 && lfc_task_active(&state));
	assert(!lfc_task_observe(&state, 1).counters_available);
	copy = state;
	other.backend++;
	assert(!lfc_task_claim(&state, 1, other, 101));
	assert(memcmp(&state, &copy, sizeof(state)) == 0);
	other = owner;
	other.user++;
	assert(!lfc_task_claim(&state, 1, other, 101));
	other = owner;
	other.database++;
	assert(!lfc_task_claim(&state, 1, other, 101));
	assert(!lfc_task_claim(&state, 0, owner, 101));
	assert(!lfc_task_claim(&state, 2, owner, 101));
	assert(lfc_task_reserve(&state, owner, 101, 50) == LFC_TASK_BUSY);
	assert(lfc_task_claim(&state, 1, owner, 101));
	assert(!lfc_task_claim(&state, 1, owner, 102));
	assert(!lfc_task_run(&state, 1));
	assert(lfc_task_start_resources(&state, 1));
	assert(lfc_task_run(&state, 1));
	lfc_task_expire(&state, UINT64_MAX);
	assert(state.phase == LFC_TASK_RUNNING);
	assert(!lfc_task_finish(&state, 1, false, true));
	assert(state.phase == LFC_TASK_RETAINED);
	assert(lfc_task_reserve(&state, owner, 1000, 50) == LFC_TASK_BUSY);
	assert(!lfc_task_observe(&state, 1).quiescent);
	assert(lfc_task_finish(&state, 1, true, true));
	assert(lfc_task_finish(&state, 1, true, true));
	assert(lfc_task_observe(&state, 1).quiescent);
}

static void
test_expiry_and_resource_unknown(void)
{
	LfcPrewarmIdentity state = {0};
	assert(lfc_task_reserve(&state, owner, 100, 10) == LFC_TASK_ACCEPTED);
	lfc_task_expire(&state, 109);
	assert(state.phase == LFC_TASK_RESERVED);
	assert(!lfc_task_claim(&state, 1, owner, 110));
	assert(state.phase == LFC_TASK_STOPPED);
	assert(lfc_task_reserve(&state, owner, 111, 10) == LFC_TASK_ACCEPTED);
	assert(state.sequence == 2);
	assert(lfc_task_claim(&state, 2, owner, 112));
	lfc_task_expire(&state, UINT64_MAX);
	assert(state.phase == LFC_TASK_PREPARING);
	assert(lfc_task_start_resources(&state, 2));
	assert(!lfc_task_finish(&state, 2, true, false));
	assert(state.phase == LFC_TASK_RETAINED && lfc_task_active(&state));
	lfc_task_expire(&state, UINT64_MAX);
	assert(state.phase == LFC_TASK_RETAINED);
	assert(lfc_task_reserve(&state, owner, 999, 10) == LFC_TASK_BUSY);
}

static void
test_superseded_is_not_new_task_metrics(void)
{
	LfcPrewarmIdentity state = {0};
	LfcPrewarmTaskObservation old;
	assert(lfc_task_reserve(&state, owner, 100, 10) == LFC_TASK_ACCEPTED);
	assert(lfc_task_finish(&state, 1, true, true));
	assert(lfc_task_reserve(&state, owner, 101, 10) == LFC_TASK_ACCEPTED);
	assert(lfc_task_claim(&state, 2, owner, 102));
	assert(lfc_task_start_resources(&state, 2));
	assert(lfc_task_run(&state, 2));
	assert(lfc_task_observe(&state, 2).counters_available);
	old = lfc_task_observe(&state, 1);
	assert(old.known && old.superseded && old.quiescent && !old.counters_available);
	assert(!lfc_task_observe(&state, 2).quiescent);
	assert(!lfc_task_observe(&state, 3).known);
	assert(!lfc_task_finish(&state, 1, true, true));
	assert(state.poisoned);
	assert(!lfc_task_observe(&state, 1).known);
	assert(!lfc_task_observe(&state, 2).known);
	assert(lfc_task_reserve(&state, owner, 1000, 10) == LFC_TASK_BUSY);
}

static void
test_invalid_inputs_and_exhaustion(void)
{
	LfcPrewarmIdentity state = {0}, copy = state;
	LfcPrewarmActor invalid = owner;
	invalid.backend = 0;
	assert(lfc_task_reserve(&state, invalid, 100, 10) == LFC_TASK_INVALID);
	assert(lfc_task_reserve(&state, owner, 0, 10) == LFC_TASK_INVALID);
	assert(lfc_task_reserve(&state, owner, 100, 0) == LFC_TASK_INVALID);
	assert(lfc_task_reserve(&state, owner, UINT64_MAX, 1) == LFC_TASK_INVALID);
	assert(memcmp(&state, &copy, sizeof(state)) == 0);
	assert(!lfc_task_observe(&state, 0).known);
	state.sequence = UINT64_MAX - 1;
	state.phase = LFC_TASK_STOPPED;
	state.owner = owner;
	assert(lfc_task_reserve(&state, owner, 100, 10) == LFC_TASK_ACCEPTED);
	assert(state.sequence == UINT64_MAX);
	assert(lfc_task_finish(&state, UINT64_MAX, true, true));
	assert(lfc_task_reserve(&state, owner, 101, 10) == LFC_TASK_EXHAUSTED);
	assert(state.sequence == UINT64_MAX && !lfc_task_active(&state));
}

static void
test_corrupt_shape_never_releases(void)
{
	LfcPrewarmIdentity state = {0};
	assert(lfc_task_reserve(&state, owner, 100, 10) == LFC_TASK_ACCEPTED);
	assert(lfc_task_claim(&state, 1, owner, 101));
	assert(lfc_task_start_resources(&state, 1));
	assert(!lfc_task_start_resources(&state, 1));
	assert(lfc_task_run(&state, 1));
	state.phase = LFC_TASK_STOPPED; /* 错误来源仍带原资源标记。 */
	assert(!lfc_task_observe(&state, 1).known);
	assert(lfc_task_active(&state));
	assert(lfc_task_reserve(&state, owner, 999, 10) == LFC_TASK_BUSY);
	assert(state.poisoned);
	assert(!lfc_task_finish(&state, 1, true, true));
}

int
main(void)
{
	test_reservation_and_original_actor();
	test_expiry_and_resource_unknown();
	test_superseded_is_not_new_task_metrics();
	test_invalid_inputs_and_exhaustion();
	test_corrupt_shape_never_releases();
	puts("PASS: original prewarm identity, actors, expiry, retained state and no counter reuse");
	return 0;
}
