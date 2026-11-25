/*
 * 原预热任务的有界身份状态机。所有生产调用都持原 lfc_lock；本文件不签发
 * 票据、不认证调用者、不执行 I/O，也不授予资源释放。Actor 和原序号必须
 * 由 PG/签名入口给出；真正停止和 DSM 退出只能由原管理器证明。
 */
#ifndef NEON_LFC_PREWARM_TASK_H
#define NEON_LFC_PREWARM_TASK_H

#include <stdbool.h>
#include <stdint.h>

typedef enum LfcPrewarmTaskPhase
{
	LFC_TASK_NONE,
	LFC_TASK_RESERVED,
	LFC_TASK_PREPARING,
	LFC_TASK_RUNNING,
	LFC_TASK_STOPPED,
	LFC_TASK_RETAINED
} LfcPrewarmTaskPhase;

typedef struct LfcPrewarmActor
{
	int64_t backend;
	uint32_t user;
	uint32_t database;
} LfcPrewarmActor;

typedef struct LfcPrewarmIdentity
{
	uint64_t sequence;
	uint64_t expires_us;
	LfcPrewarmActor owner;
	LfcPrewarmTaskPhase phase;
	bool resources_started;
	bool counters_valid;
	bool poisoned;
} LfcPrewarmIdentity;

typedef enum LfcPrewarmReserveResult
{
	LFC_TASK_ACCEPTED,
	LFC_TASK_BUSY,
	LFC_TASK_EXHAUSTED,
	LFC_TASK_INVALID
} LfcPrewarmReserveResult;

typedef struct LfcPrewarmTaskObservation
{
	bool known;
	bool superseded;
	bool quiescent;
	bool counters_available;
	LfcPrewarmTaskPhase phase;
} LfcPrewarmTaskObservation;

static inline bool
lfc_task_actor_valid(LfcPrewarmActor actor)
{
	return actor.backend > 0 && actor.user != 0 && actor.database != 0;
}

static inline bool
lfc_task_shape_valid(const LfcPrewarmIdentity *identity)
{
	if (identity->phase == LFC_TASK_NONE)
		return identity->sequence == 0 && identity->expires_us == 0 &&
			!identity->resources_started && !identity->counters_valid &&
			identity->owner.backend == 0 &&
			identity->owner.user == 0 && identity->owner.database == 0;
	if (identity->sequence == 0 || !lfc_task_actor_valid(identity->owner))
		return false;
	switch (identity->phase)
	{
		case LFC_TASK_RESERVED:
			return identity->expires_us != 0 && !identity->resources_started &&
				!identity->counters_valid;
		case LFC_TASK_PREPARING:
			return identity->expires_us == 0 && !identity->counters_valid;
		case LFC_TASK_RETAINED:
			return identity->expires_us == 0;
		case LFC_TASK_RUNNING:
			return identity->expires_us == 0 && identity->resources_started &&
				identity->counters_valid;
		case LFC_TASK_STOPPED:
			return identity->expires_us == 0 && !identity->resources_started;
		default:
			return false;
	}
}

static inline bool
lfc_task_active(const LfcPrewarmIdentity *identity)
{
	return identity->poisoned || !lfc_task_shape_valid(identity) ||
		identity->phase == LFC_TASK_RESERVED ||
		identity->phase == LFC_TASK_PREPARING || identity->phase == LFC_TASK_RUNNING ||
		identity->phase == LFC_TASK_RETAINED;
}

/* 只有尚无任何可能资源的准备预约可过期；PREPARING 起不靠时钟退款。 */
static inline void
lfc_task_expire(LfcPrewarmIdentity *identity, uint64_t now_us)
{
	if (!lfc_task_shape_valid(identity))
	{
		identity->poisoned = true;
		return;
	}
	if (!identity->poisoned && identity->phase == LFC_TASK_RESERVED &&
		!identity->resources_started && now_us != 0 && now_us >= identity->expires_us)
	{
		identity->phase = LFC_TASK_STOPPED;
		identity->expires_us = 0;
	}
}

static inline LfcPrewarmReserveResult
lfc_task_reserve(LfcPrewarmIdentity *identity, LfcPrewarmActor actor,
				 uint64_t now_us, uint64_t timeout_us)
{
	if (!lfc_task_actor_valid(actor) || now_us == 0 || timeout_us == 0 ||
		timeout_us > UINT64_MAX - now_us)
		return LFC_TASK_INVALID;
	lfc_task_expire(identity, now_us);
	if (lfc_task_active(identity))
		return LFC_TASK_BUSY;
	if (identity->sequence == UINT64_MAX)
		return LFC_TASK_EXHAUSTED;
	identity->sequence++;
	identity->owner = actor;
	identity->expires_us = now_us + timeout_us;
	identity->phase = LFC_TASK_RESERVED;
	identity->resources_started = false;
	identity->counters_valid = false;
	return LFC_TASK_ACCEPTED;
}

static inline bool
lfc_task_claim(LfcPrewarmIdentity *identity, uint64_t sequence,
			   LfcPrewarmActor actor, uint64_t now_us)
{
	if (!lfc_task_shape_valid(identity))
	{
		identity->poisoned = true;
		return false;
	}
	if (identity->poisoned || sequence == 0 || sequence != identity->sequence ||
		identity->phase != LFC_TASK_RESERVED || now_us == 0 ||
		!lfc_task_actor_valid(actor) || actor.backend != identity->owner.backend ||
		actor.user != identity->owner.user || actor.database != identity->owner.database)
		return false;
	lfc_task_expire(identity, now_us);
	if (identity->phase != LFC_TASK_RESERVED)
		return false;
	identity->phase = LFC_TASK_PREPARING;
	identity->expires_us = 0;
	return true;
}

/* 在可能创建 DSM 前设置，ERROR/FATAL 放锁也不能暴露一个可过期的预约。 */
static inline bool
lfc_task_start_resources(LfcPrewarmIdentity *identity, uint64_t sequence)
{
	if (identity->poisoned || sequence == 0 || sequence != identity->sequence ||
		!lfc_task_shape_valid(identity) || identity->phase != LFC_TASK_PREPARING ||
		identity->resources_started)
		return false;
	identity->resources_started = true;
	return true;
}

static inline bool
lfc_task_run(LfcPrewarmIdentity *identity, uint64_t sequence)
{
	if (identity->poisoned || sequence == 0 || sequence != identity->sequence ||
		!lfc_task_shape_valid(identity) || identity->phase != LFC_TASK_PREPARING ||
		!identity->resources_started)
		return false;
	identity->phase = LFC_TASK_RUNNING;
	identity->counters_valid = true;
	return true;
}

/* 失败收尾也只接受原序号；错序号永久保留未知，不能覆盖后继的来源。 */
static inline bool
lfc_task_finish(LfcPrewarmIdentity *identity, uint64_t sequence,
				bool workers_stopped, bool resources_released)
{
	if (identity->poisoned)
		return false;
	if (!lfc_task_shape_valid(identity) || sequence == 0 ||
		sequence != identity->sequence || identity->phase == LFC_TASK_NONE)
	{
		identity->poisoned = true;
		return false;
	}
	if (identity->phase == LFC_TASK_STOPPED)
	{
		if (workers_stopped && resources_released)
			return true;
		identity->poisoned = true;
		return false;
	}
	identity->expires_us = 0;
	if (!workers_stopped || !resources_released)
	{
		identity->phase = LFC_TASK_RETAINED;
		return false;
	}
	identity->resources_started = false;
	identity->phase = LFC_TASK_STOPPED;
	return true;
}

/* 票据的 boot/user/database 签名必须先由原生入口验证；本函数不做认证。
 * 较旧的有效原序号只证明已经退出，不借用新任务的计数。 */
static inline LfcPrewarmTaskObservation
lfc_task_observe(const LfcPrewarmIdentity *identity, uint64_t sequence)
{
	LfcPrewarmTaskObservation result = {0};

	if (identity->poisoned || !lfc_task_shape_valid(identity) ||
		sequence == 0 || sequence > identity->sequence)
		return result;
	result.known = true;
	if (sequence < identity->sequence)
	{
		result.superseded = true;
		result.quiescent = true;
		result.phase = LFC_TASK_STOPPED;
		return result;
	}
	result.phase = identity->phase;
	result.quiescent = identity->phase == LFC_TASK_STOPPED;
	result.counters_available = identity->counters_valid &&
		(identity->phase == LFC_TASK_STOPPED || identity->phase == LFC_TASK_RUNNING ||
		 identity->phase == LFC_TASK_RETAINED);
	return result;
}

#endif
