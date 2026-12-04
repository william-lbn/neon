/*-------------------------------------------------------------------------
 *
 * communicator.h
 *	  internal interface for communicating with remote pageservers
 *
 *
 * Portions Copyright (c) 1996-2021, PostgreSQL Global Development Group
 * Portions Copyright (c) 1994, Regents of the University of California
 *
 *-------------------------------------------------------------------------
 */
#ifndef COMMUNICATOR_h
#define COMMUNICATOR_h

#include "neon_pgversioncompat.h"

#include "storage/buf_internals.h"

#include "pagestore_client.h"

/* initialization at postmaster startup */
extern void pg_init_communicator(void);

/* initialization at backend startup */
extern void communicator_init(void);
extern bool communicator_prewarm_cost(uint32 slots, uint64 *bytes);
extern void communicator_prepare_prewarm(uint32 slots);

extern bool communicator_exists(NRelFileInfo rinfo, ForkNumber forkNum,
								neon_request_lsns *request_lsns);
extern BlockNumber communicator_nblocks(NRelFileInfo rinfo, ForkNumber forknum,
										neon_request_lsns *request_lsns);
extern int64 communicator_dbsize(Oid dbNode, neon_request_lsns *request_lsns);
extern void communicator_read_at_lsnv(NRelFileInfo rinfo, ForkNumber forkNum,
									  BlockNumber base_blockno, neon_request_lsns *request_lsns,
									  void **buffers, BlockNumber nblocks, const bits8 *mask);
extern int communicator_prefetch_lookupv(NRelFileInfo rinfo, ForkNumber forknum, BlockNumber blocknum,
										 neon_request_lsns *lsns,
										 BlockNumber nblocks, void **buffers, bits8 *mask);
extern void communicator_prefetch_register_bufferv(BufferTag tag, neon_request_lsns *frlsns,
												   BlockNumber nblocks, const bits8 *mask);
/* true 仅表示原有效页面已实际安装到 LFC；错误/断连/未安装均为 false。 */
typedef enum LfcReadCompletion
{
	LFC_READ_UNCONFIRMED,
	LFC_READ_ANSWERED,
	LFC_READ_INSTALLED
} LfcReadCompletion;

extern bool communicator_prefetch_receive(BufferTag tag);
extern LfcReadCompletion communicator_prewarm_receive(BufferTag tag);
extern bool communicator_prewarm_response_set_intact(void);

extern int communicator_read_slru_segment(SlruKind kind, int64 segno,
										  neon_request_lsns *request_lsns,
										  void *buffer);

extern void communicator_reconfigure_timeout_if_needed(void);
extern void communicator_prefetch_pump_state(void);


#endif
