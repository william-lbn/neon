#ifndef LFC_PREWARM_PROVIDER_H
#define LFC_PREWARM_PROVIDER_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

/* Only the original reservation may carry this bounded row-major bundle. */
#define LFC_PROVIDER_BUNDLE_HEADER 8
#define LFC_PROVIDER_TOKEN_MAX 2048
#define LFC_PROVIDER_BUNDLE_MAX (64 * 1024)
#define LFC_PROVIDER_WIRE_VERSION 1

typedef struct LfcProviderBundle
{
	const uint8_t *bytes;
	size_t length;
	unsigned workers;
	unsigned shards;
} LfcProviderBundle;

static inline bool
lfc_provider_token_format(const uint8_t *data, size_t length)
{
	unsigned sections = 1;
	size_t section_position = 0;

	if (length > LFC_PROVIDER_TOKEN_MAX)
		return false;
	for (size_t i = 0; i < length; i++)
	{
		uint8_t c = data[i];

		if (c == '.')
		{
			if (section_position == 0 || sections == 3)
				return false;
			sections++;
			section_position = 0;
		}
		else if ((c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') ||
				 (c >= '0' && c <= '9') || c == '-' || c == '_')
			section_position++;
		else
			return false;
	}
	return sections == 3 && section_position > 0;
}

/* Shape validation deliberately has no authority over the provider's signed claims. */
static inline bool
lfc_provider_read_bundle(const uint8_t *data, size_t length,
						 unsigned workers, unsigned max_shards, LfcProviderBundle *result)
{
	LfcProviderBundle bundle;
	size_t position = LFC_PROVIDER_BUNDLE_HEADER;
	uint8_t count_hi;
	uint8_t count_lo;

	if (data == NULL || result == NULL || length < position || length > LFC_PROVIDER_BUNDLE_MAX ||
		data[0] != 'L' || data[1] != 'F' || data[2] != 'P' || data[3] != 'W' ||
		data[4] != LFC_PROVIDER_WIRE_VERSION || workers == 0 || data[5] != workers)
		return false;
	count_hi = data[6];
	count_lo = data[7];
	bundle = (LfcProviderBundle) {data, length, workers, (count_hi << 8) | count_lo};
	if (bundle.shards == 0 || bundle.shards > max_shards)
		return false;

	for (unsigned worker = 0; worker < workers; worker++)
	{
		for (unsigned shard = 0; shard < bundle.shards; shard++)
		{
			size_t token_length;

			if (length - position < 2)
				return false;
			token_length = ((size_t) data[position] << 8) | data[position + 1];
			position += 2;
			if (length - position < token_length ||
				!lfc_provider_token_format(data + position, token_length))
				return false;
			position += token_length;
		}
	}
	if (position != length)
		return false;
	*result = bundle;
	return true;
}

/* Only a fully validated bundle is accepted here. A missing shard cannot fall back. */
static inline bool
lfc_provider_worker_token(const LfcProviderBundle *bundle, unsigned worker,
						  unsigned shard, const uint8_t **token, size_t *length)
{
	const uint8_t *position = bundle->bytes + LFC_PROVIDER_BUNDLE_HEADER;
	size_t index;

	if (worker >= bundle->workers || shard >= bundle->shards)
		return false;
	index = (size_t) worker * bundle->shards + shard;
	for (size_t i = 0; i < index; i++)
		position += 2 + (((size_t) position[0] << 8) | position[1]);
	*length = ((size_t) position[0] << 8) | position[1];
	*token = position + 2;
	return true;
}

#endif
