/* Standalone PGXS check. A failure returns its source line even without assert. */
#include "postgres.h"
#include "neon.h"
#include "walproposer_sync.h"

#define SYNC_CHECK(expr) do { if (!(expr)) return __LINE__; } while (0)

static WalProposer wp;
static SafekeeperId first[3];
static SafekeeperId next[3];

static void
setup(int n, Generation gen)
{
	memset(&wp, 0, sizeof(wp));
	wp.n_safekeepers = n;
	wp.propTermStartLsn = 42;
	wp.propTerm = 8;
	wp.mconf.generation = gen;
	for (int i = 0; i < n; i++)
	{
		Safekeeper *sk = &wp.safekeeper[i];

		sk->greetResponse.nodeId = i + 1;
		sk->state = SS_ACTIVE;
		sk->appendResponse.term = wp.propTerm;
		sk->appendResponse.generation = gen;
		sk->appendResponse.flushLsn = 42;
		sk->appendResponse.commitLsn = 42;
	}
}

int
main(void)
{
	Safekeeper *a = &wp.safekeeper[0];
	Safekeeper *b = &wp.safekeeper[1];
	Safekeeper *c = &wp.safekeeper[2];
	Safekeeper *d = &wp.safekeeper[3];
	MembershipConfiguration peer;
	SafekeeperId reordered[3];

	/* Static membership. Preserve one missing node, wait for every live one. */
	setup(3, INVALID_GENERATION);
	a->greetResponse.nodeId = 0;
	SYNC_CHECK(SyncQuorumRecorded(&wp, 42));
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 41));
	c->appendResponse.commitLsn = 41;
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 42));
	c->state = SS_OFFLINE;
	SYNC_CHECK(SyncQuorumRecorded(&wp, 42));

	/* Old rule could succeed with B's cached flush but only A's commit. */
	b->state = SS_OFFLINE;
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 42));
	b->state = SS_WAIT_ELECTED;
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 42));
	SyncForgetConnection(&wp, b);
	b->state = SS_ACTIVE;
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 42));
	b->appendResponse = a->appendResponse;
	SYNC_CHECK(SyncQuorumRecorded(&wp, 42));
	b->greetResponse.nodeId = a->greetResponse.nodeId;
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 42));

	setup(1, INVALID_GENERATION);
	SYNC_CHECK(SyncQuorumRecorded(&wp, 42));
	wp.safekeepers_generation = 1;
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 42));
	wp.safekeepers_generation = INVALID_GENERATION;
	wp.propTermStartLsn = InvalidXLogRecPtr;
	SYNC_CHECK(!SyncQuorumRecorded(&wp, InvalidXLogRecPtr));

	/* Neither repeated feedback nor an earlier term can fill an empty slot. */
	setup(4, 7);
	for (int i = 0; i < 3; i++)
	{
		first[i].node_id = i + 1;
		next[i].node_id = i + 2;
	}
	wp.mconf.members.len = 3;
	wp.mconf.members.m = first;
	c->state = SS_OFFLINE;
	d->state = SS_OFFLINE;
	SYNC_CHECK(SyncQuorumRecorded(&wp, 42));
	b->appendResponse.generation = 6;
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 42));
	b->appendResponse.generation = 7;
	b->appendResponse.term = 7;
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 42));
	b->appendResponse.term = 9;
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 42));
	b->appendResponse.term = 8;
	b->appendResponse.flushLsn = 41;
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 42));
	b->appendResponse.flushLsn = 42;
	b->appendResponse.commitLsn = 43;
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 42));
	b->appendResponse.commitLsn = 42;
	SYNC_CHECK(SyncQuorumRecorded(&wp, 42));

	/* {1,2,3} and {2,3,4}. Node 2 can contribute to both majorities. */
	wp.mconf.new_members.len = 3;
	wp.mconf.new_members.m = next;
	peer = wp.mconf;
	reordered[0] = first[2];
	reordered[1] = first[0];
	reordered[2] = first[1];
	peer.members.m = reordered;
	SYNC_CHECK(!SyncConflicts(&wp.mconf, &peer));
	reordered[1].node_id = 5;
	SYNC_CHECK(SyncConflicts(&wp.mconf, &peer));
	peer.generation--;
	SYNC_CHECK(!SyncConflicts(&wp.mconf, &peer));
	peer = wp.mconf;
	peer.new_members.len = 0;
	SYNC_CHECK(SyncConflicts(&wp.mconf, &peer));
	peer = wp.mconf;
	peer.new_members.m = first;
	SYNC_CHECK(SyncConflicts(&wp.mconf, &peer));
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 42));
	d->state = SS_ACTIVE;
	SYNC_CHECK(SyncQuorumRecorded(&wp, 42));
	a->state = SS_OFFLINE;
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 42));
	c->state = SS_ACTIVE;
	d->state = SS_OFFLINE;
	SYNC_CHECK(SyncQuorumRecorded(&wp, 42));
	next[0].node_id = 3;
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 42));
	next[0].node_id = 0;
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 42));
	next[0].node_id = 2;
	first[0].node_id = 2;
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 42));
	first[0].node_id = 1;
	wp.mconf.members.len = MAX_SAFEKEEPERS + 1;
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 42));
	wp.mconf.members.len = 3;

	/* Disconnect removes both maps for that slot, not its neighbors. */
	wp.members_safekeepers[1] = b;
	wp.members_safekeepers[2] = c;
	wp.new_members_safekeepers[0] = b;
	wp.new_members_safekeepers[1] = c;
	SyncForgetConnection(&wp, b);
	SYNC_CHECK(wp.members_safekeepers[1] == NULL);
	SYNC_CHECK(wp.new_members_safekeepers[0] == NULL);
	SYNC_CHECK(wp.members_safekeepers[2] == c);
	SYNC_CHECK(wp.new_members_safekeepers[1] == c);
	SYNC_CHECK(b->appendResponse.flushLsn == InvalidXLogRecPtr);
	SYNC_CHECK(b->appendResponse.commitLsn == InvalidXLogRecPtr);
	SYNC_CHECK(!SyncQuorumRecorded(&wp, 42));
	return 0;
}
