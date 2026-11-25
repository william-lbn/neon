/*
 * 仅供原 PG 维护入口签发/复核预热身份，不是资源票据。key 必须来自本 boot
 * 一次性强随机共享来源，SQL user/database 必须取本连接真实身份，不能取
 * 调用者自报字段。固定长度/小写编码拒绝别名；失败不改输出，不记录秘密。
 */
#ifndef NEON_LFC_PREWARM_TASK_AUTH_H
#define NEON_LFC_PREWARM_TASK_AUTH_H

#include "postgres.h"
#include "common/hmac.h"
#include "port.h"

#define LFC_TASK_KEY_BYTES 32
#define LFC_TASK_TOKEN_LENGTH 81

static inline int
lfc_task_hex_value(unsigned char ch)
{
	if (ch >= '0' && ch <= '9')
		return ch - '0';
	if (ch >= 'a' && ch <= 'f')
		return ch - 'a' + 10;
	return -1;
}

static inline bool
lfc_task_sign_token(const uint8 *key, uint64 sequence, uint32 user, uint32 database,
					char token[LFC_TASK_TOKEN_LENGTH + 1])
{
	static const uint8 domain[] = "neon-lfc-prewarm-task-v2";
	static const char hex[] = "0123456789abcdef";
	uint8 message[sizeof(domain) + 16];
	uint8 mac[32];
	char result[LFC_TASK_TOKEN_LENGTH + 1];
	pg_hmac_ctx *ctx;
	bool valid;

	if (key == NULL || token == NULL || sequence == 0 || user == 0 || database == 0)
		return false;
	memcpy(message, domain, sizeof(domain)); /* 域分隔含结尾 NUL。 */
	for (int i = 0; i < 8; i++)
		message[sizeof(domain) + i] = (uint8) (sequence >> (56 - 8*i));
	for (int i = 0; i < 4; i++)
	{
		message[sizeof(domain) + 8 + i] = (uint8) (user >> (24 - 8*i));
		message[sizeof(domain) + 12 + i] = (uint8) (database >> (24 - 8*i));
	}
	ctx = pg_hmac_create(PG_SHA256);
	if (ctx == NULL)
		return false;
	valid = pg_hmac_init(ctx, key, LFC_TASK_KEY_BYTES) >= 0 &&
		pg_hmac_update(ctx, message, sizeof(message)) >= 0 &&
		pg_hmac_final(ctx, mac, sizeof(mac)) >= 0;
	pg_hmac_free(ctx);
	if (!valid)
		return false;
	for (int i = 0; i < 16; i++)
		result[i] = hex[(sequence >> (60 - 4*i)) & 15];
	result[16] = ':';
	for (int i = 0; i < 32; i++)
	{
		result[17 + 2*i] = hex[mac[i] >> 4];
		result[18 + 2*i] = hex[mac[i] & 15];
	}
	result[LFC_TASK_TOKEN_LENGTH] = '\0';
	memcpy(token, result, sizeof(result));
	return true;
}

static inline bool
lfc_task_verify_token(const uint8 *key, const char *token, size_t length,
					 uint32 user, uint32 database, uint64 *sequence)
{
	char expected[LFC_TASK_TOKEN_LENGTH + 1];
	uint64 candidate = 0;

	if (key == NULL || token == NULL || sequence == NULL ||
		length != LFC_TASK_TOKEN_LENGTH || token[16] != ':')
		return false;
	for (size_t i = 0; i < length; i++)
	{
		int value;

		if (i == 16)
			continue;
		value = lfc_task_hex_value((unsigned char) token[i]);
		if (value < 0)
			return false;
		if (i < 16)
			candidate = (candidate << 4) | (uint64) value;
	}
	if (!lfc_task_sign_token(key, candidate, user, database, expected) ||
		timingsafe_bcmp(expected + 17, token + 17, 64) != 0)
		return false;
	*sequence = candidate;
	return true;
}

#endif
