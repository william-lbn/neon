#ifndef NEON_WALPROPOSER_SYNC_H
#define NEON_WALPROPOSER_SYNC_H

#include "walproposer.h"

static inline void
SyncForgetConnection(WalProposer *wp, Safekeeper *sk)
{
	/* Slot reuse must not attribute a new node's feedback to an old ID. */
	memset(&sk->appendResponse, 0, sizeof(sk->appendResponse));
	for (int i = 0; i < MAX_SAFEKEEPERS; i++)
	{
		if (wp->members_safekeepers[i] == sk)
			wp->members_safekeepers[i] = NULL;
		if (wp->new_members_safekeepers[i] == sk)
			wp->new_members_safekeepers[i] = NULL;
	}
}

/*
 * Only used by --sync-safekeepers. A flush quorum is sufficient for the
 * proposer to advance commitLsn, but not to say that a quorum has recorded it.
 * Keep ordinary streaming and its across-reconnect progress cache unchanged.
 */
static inline bool
SyncValidMemberSet(const MemberSet *set)
{
	if (set->len == 0 || set->len > MAX_SAFEKEEPERS || set->m == NULL)
		return false;
	for (uint32 i = 0; i < set->len; i++)
	{
		if (set->m[i].node_id == 0)
			return false;
		for (uint32 j = 0; j < i; j++)
			if (set->m[i].node_id == set->m[j].node_id)
				return false;
	}
	return true;
}

/* The same generation must describe the same voters, independent of order. */
static inline bool
SyncSameMembers(const MemberSet *left, const MemberSet *right)
{
	if (left->len != right->len)
		return false;
	if (left->len == 0)
		return true;
	if (!SyncValidMemberSet(left) || !SyncValidMemberSet(right))
		return false;
	for (uint32 i = 0; i < left->len; i++)
	{
		uint32		j;

		for (j = 0; j < right->len; j++)
			if (left->m[i].node_id == right->m[j].node_id)
				break;
		if (j == right->len)
			return false;
	}
	return true;
}

static inline bool
SyncConflicts(const MembershipConfiguration *known, const MembershipConfiguration *peer)
{
	return peer->generation != INVALID_GENERATION &&
		peer->generation == known->generation &&
		(!SyncSameMembers(&known->members, &peer->members) ||
		 !SyncSameMembers(&known->new_members, &peer->new_members));
}

/*
 * Do not let two live endpoints for one node participate in the election.
 * Static configurations (including the simulator) can have a node zero.
 * Generation-based configurations map only nonzero IDs.
 */
static inline bool
SyncUniqueEndpoint(const WalProposer *wp, const Safekeeper *sk)
{
	for (int i = 0; i < wp->n_safekeepers; i++)
	{
		const Safekeeper *other = &wp->safekeeper[i];

		if (other != sk && other->state >= SS_WAIT_VOTING &&
			other->greetResponse.nodeId == sk->greetResponse.nodeId)
			return false;
	}
	return true;
}

static inline bool
SyncMemberMajority(const MemberSet *set, const NNodeId *ids, uint32 n)
{
	uint32		matched = 0;

	if (!SyncValidMemberSet(set))
		return false;
	for (uint32 i = 0; i < set->len; i++)
		for (uint32 j = 0; j < n; j++)
			if (set->m[i].node_id == ids[j])
			{
				matched++;
				break;
			}
	return matched > set->len / 2;
}

static inline bool
SyncQuorumRecorded(const WalProposer *wp, XLogRecPtr quorumFlush)
{
	const MembershipConfiguration *conf = &wp->mconf;
	XLogRecPtr	target = wp->propTermStartLsn;
	NNodeId		ids[MAX_SAFEKEEPERS];
	uint32		n = 0;

	/* The bootstrap case is handled before announcing a new term. */
	if (target == InvalidXLogRecPtr || quorumFlush != target ||
		wp->n_safekeepers <= 0 || wp->n_safekeepers > MAX_SAFEKEEPERS)
		return false;

	for (int i = 0; i < wp->n_safekeepers; i++)
	{
		const Safekeeper *sk = &wp->safekeeper[i];
		const AppendResponse *ack = &sk->appendResponse;

		if (sk->state == SS_OFFLINE)
			continue;

		/*
		 * Preserve the all-live rule for basebackup. An electing or
		 * reconnecting node cannot borrow an ACK from an earlier stream.
		 * In sync mode we never send WAL beyond the chosen term start.
		 */
		if (sk->state != SS_ACTIVE ||
			ack->generation != conf->generation || ack->term != wp->propTerm ||
			ack->flushLsn != target || ack->commitLsn != target ||
			!SyncUniqueEndpoint(wp, sk))
			return false;
		ids[n++] = sk->greetResponse.nodeId;
	}

	if (conf->generation == INVALID_GENERATION)
		return wp->safekeepers_generation == INVALID_GENERATION &&
			n > (uint32) wp->n_safekeepers / 2;

	/* An overlapping member can count once in each set, never twice in one. */
	return SyncMemberMajority(&conf->members, ids, n) &&
		(conf->new_members.len == 0 ||
		 SyncMemberMajority(&conf->new_members, ids, n));
}

#endif							/* NEON_WALPROPOSER_SYNC_H */
