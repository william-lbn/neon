#include "../lfc_access_tracker.h"
#include <assert.h>
#include <stdio.h>

int
main(void)
{
    LfcAccessTracker t = {0};

    assert(!lfc_accesses_drained(&t, false));
    lfc_access_count_add(&t.operations, &t.uncertain);
    lfc_access_count_add(&t.io_scopes, &t.uncertain);
    assert(!lfc_accesses_drained(&t, true));
    /* 关闭换代不清共享责任；同步返回和逻辑 pin 必须分别结清。 */
    lfc_access_count_remove(&t.io_scopes, 1, &t.uncertain);
    assert(!lfc_accesses_drained(&t, true));
    lfc_access_count_remove(&t.operations, 1, &t.uncertain);
    assert(lfc_accesses_drained(&t, true));
    lfc_access_count_remove(&t.operations, 1, &t.uncertain);
    assert(!lfc_accesses_drained(&t, true));
    assert(t.operations == 0 && t.uncertain);
    t = (LfcAccessTracker) {.operations = UINT64_MAX};
    lfc_access_count_add(&t.operations, &t.uncertain);
    assert(t.operations == UINT64_MAX && t.uncertain);
    lfc_access_count_remove(&t.operations, UINT64_MAX, &t.uncertain);
    assert(!lfc_accesses_drained(&t, true));
    t = (LfcAccessTracker) {.operations = 3, .io_scopes = 2};
    lfc_access_count_remove(&t.operations, 3, &t.uncertain);
    lfc_access_count_remove(&t.io_scopes, 2, &t.uncertain);
    assert(lfc_accesses_drained(&t, true));
    puts("PASS: 跨代同步作用域、分离结清、下溢/溢出永久关闭证明");
    return 0;
}
