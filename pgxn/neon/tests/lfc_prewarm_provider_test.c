#include <assert.h>
#include <string.h>

#include "../lfc_prewarm_provider.h"

static const uint8_t two_workers_two_shards[] = {
	'L', 'F', 'P', 'W', 1, 2, 0, 2,
	0, 5, 'a', '.', 'b', '.', 'c',
	0, 5, 'd', '.', 'e', '.', 'f',
	0, 5, 'g', '.', 'h', '.', 'i',
	0, 5, 'j', '.', 'k', '.', 'l',
};

int
main(void)
{
	LfcProviderBundle bundle = {0};
	size_t length;
	const uint8_t *token;
	uint8_t changed[sizeof(two_workers_two_shards) + 1];

	assert(lfc_provider_read_bundle(two_workers_two_shards, sizeof(two_workers_two_shards), 2, 128, &bundle));
	assert(lfc_provider_worker_token(&bundle, 0, 1, &token, &length));
	assert(length == 5 && memcmp(token, "d.e.f", length) == 0);
	assert(lfc_provider_worker_token(&bundle, 1, 0, &token, &length));
	assert(length == 5 && memcmp(token, "g.h.i", length) == 0);
	assert(!lfc_provider_worker_token(&bundle, 2, 0, &token, &length));
	assert(!lfc_provider_worker_token(&bundle, 0, 2, &token, &length));
	assert(!lfc_provider_read_bundle(two_workers_two_shards, sizeof(two_workers_two_shards), 1, 128, &bundle));
	assert(!lfc_provider_read_bundle(two_workers_two_shards, sizeof(two_workers_two_shards), 2, 1, &bundle));
	for (size_t prefix = 0; prefix < sizeof(two_workers_two_shards); prefix++)
		assert(!lfc_provider_read_bundle(two_workers_two_shards, prefix, 2, 128, &bundle));
	memcpy(changed, two_workers_two_shards, sizeof(two_workers_two_shards));
	changed[sizeof(two_workers_two_shards)] = 0;
	assert(!lfc_provider_read_bundle(changed, sizeof(changed), 2, 128, &bundle));
	changed[10] = 0;
	assert(!lfc_provider_read_bundle(changed, sizeof(two_workers_two_shards), 2, 128, &bundle));
	changed[10] = '.';
	assert(!lfc_provider_read_bundle(changed, sizeof(two_workers_two_shards), 2, 128, &bundle));
	changed[10] = 'a';
	changed[8] = 0xff;
	assert(!lfc_provider_read_bundle(changed, sizeof(two_workers_two_shards), 2, 128, &bundle));
	return 0;
}
