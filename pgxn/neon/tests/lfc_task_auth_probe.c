/* 只被独立 PG 夹具包含，不加入产品 Makefile/SQL。使用真实 core HMAC。 */
#include "../lfc_prewarm_task_auth.h"
#include <stdint.h>

#define TASK_AUTH_CHECK(condition) do { \
    if (!(condition)) elog(ERROR, "isolated task auth assertion failed: %s", #condition); \
} while (0)

PG_FUNCTION_INFO_V1(lfc_test_task_auth);
Datum
lfc_test_task_auth(PG_FUNCTION_ARGS)
{
    static const char golden[] = "0000000000000001:52ca62e0b1cee531e9316f17c23804af80d2381b64ec04da6aeb88113a0cd0cf";
    uint8 key[LFC_TASK_KEY_BYTES], new_boot[LFC_TASK_KEY_BYTES];
    char token[LFC_TASK_TOKEN_LENGTH + 1], changed[LFC_TASK_TOKEN_LENGTH + 1];
    uint64 sequence;

    for (int i = 0; i < LFC_TASK_KEY_BYTES; i++)
        key[i] = (uint8) i;
    memcpy(new_boot, key, sizeof(key));
    new_boot[0] ^= 1;
    TASK_AUTH_CHECK(lfc_task_sign_token(key, 1, 10, 20, token));
    TASK_AUTH_CHECK(strcmp(token, golden) == 0); /* Python hmac 独立计算的标准向量。 */
    sequence = 99;
    TASK_AUTH_CHECK(lfc_task_verify_token(key, token, LFC_TASK_TOKEN_LENGTH, 10, 20, &sequence));
    TASK_AUTH_CHECK(sequence == 1);
    sequence = 99;
    TASK_AUTH_CHECK(!lfc_task_verify_token(key, token, LFC_TASK_TOKEN_LENGTH, 11, 20, &sequence));
    TASK_AUTH_CHECK(sequence == 99);
    TASK_AUTH_CHECK(!lfc_task_verify_token(key, token, LFC_TASK_TOKEN_LENGTH, 10, 21, &sequence));
    TASK_AUTH_CHECK(!lfc_task_verify_token(new_boot, token, LFC_TASK_TOKEN_LENGTH, 10, 20, &sequence));
    TASK_AUTH_CHECK(!lfc_task_verify_token(key, token, LFC_TASK_TOKEN_LENGTH - 1, 10, 20, &sequence));
    TASK_AUTH_CHECK(!lfc_task_verify_token(key, token, LFC_TASK_TOKEN_LENGTH + 1, 10, 20, &sequence));
    for (int position = 15; position <= 20; position++)
    {
        memcpy(changed, token, sizeof(token));
        changed[position] = position == 16 ? ';' : (changed[position] == '0' ? '1' : '0');
        TASK_AUTH_CHECK(!lfc_task_verify_token(key, changed, LFC_TASK_TOKEN_LENGTH, 10, 20, &sequence));
        TASK_AUTH_CHECK(sequence == 99);
    }
    memcpy(changed, token, sizeof(token));
    changed[18] = 'A';
    TASK_AUTH_CHECK(!lfc_task_verify_token(key, changed, LFC_TASK_TOKEN_LENGTH, 10, 20, &sequence));
    changed[18] = '\0';
    TASK_AUTH_CHECK(!lfc_task_verify_token(key, changed, LFC_TASK_TOKEN_LENGTH, 10, 20, &sequence));
    memset(changed, '!', sizeof(changed));
    TASK_AUTH_CHECK(!lfc_task_sign_token(key, 0, 10, 20, changed) && changed[0] == '!');
    TASK_AUTH_CHECK(!lfc_task_sign_token(key, 1, 0, 20, changed) && changed[0] == '!');
    TASK_AUTH_CHECK(!lfc_task_sign_token(key, 1, 10, 0, changed) && changed[0] == '!');
    TASK_AUTH_CHECK(!lfc_task_sign_token(NULL, 1, 10, 20, changed) && changed[0] == '!');
    TASK_AUTH_CHECK(!lfc_task_verify_token(key, token, LFC_TASK_TOKEN_LENGTH, 10, 20, NULL));
    TASK_AUTH_CHECK(lfc_task_sign_token(key, UINT64_MAX, 10, 20, token));
    TASK_AUTH_CHECK(lfc_task_verify_token(key, token, LFC_TASK_TOKEN_LENGTH, 10, 20, &sequence));
    TASK_AUTH_CHECK(sequence == UINT64_MAX);
    PG_RETURN_BOOL(true);
}

#undef TASK_AUTH_CHECK
