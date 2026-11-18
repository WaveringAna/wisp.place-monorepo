import {
	type CacheInvalidationMessage,
	DEFAULT_CACHE_INVALIDATION_CHANNEL,
	DEFAULT_CACHE_INVALIDATION_STREAM,
	publishCacheInvalidationEvent,
	resolveCacheInvalidationStreamMaxLen,
} from '@wispplace/constants'
import { createLogger } from '@wispplace/observability'
import { getConnectedRedisClient } from './redis'

const logger = createLogger('main-app:cache-invalidation')

type DomainKind = 'wisp' | 'custom'

/** Publish one event to hosting; a missing or failing Redis is logged, never thrown. */
async function publish(event: CacheInvalidationMessage, failure: string, context: Record<string, unknown>) {
	try {
		const redis = await getConnectedRedisClient()
		if (!redis) return

		const publisher = {
			xadd: (stream: string, ...args: string[]) => redis.send('XADD', [stream, ...args]),
			publish: (channel: string, message: string) => redis.publish(channel, message),
		}
		await publishCacheInvalidationEvent(
			publisher,
			event,
			DEFAULT_CACHE_INVALIDATION_CHANNEL,
			process.env.WISP_CACHE_INVALIDATION_STREAM || DEFAULT_CACHE_INVALIDATION_STREAM,
			resolveCacheInvalidationStreamMaxLen(process.env.WISP_CACHE_INVALIDATION_STREAM_MAXLEN),
		)
	} catch (error) {
		logger.warn(`[CacheInvalidation] Failed to publish ${failure}`, {
			...context,
			errorKind: error instanceof Error ? error.name : 'UnknownError',
		})
	}
}

export async function publishDomainCacheInvalidation(
	domain: string,
	domainKind: DomainKind,
	customDomainId?: string,
): Promise<void> {
	const normalizedDomain = domain.trim().toLowerCase()
	if (!normalizedDomain) return
	await publish({ action: 'domain', domain: normalizedDomain, domainKind, customDomainId }, 'domain invalidation', {
		domain: normalizedDomain,
		domainKind,
		customDomainId,
	})
}

/** The account's claims, default or pins changed: hosting re-reads where each of its sites lives. */
export async function publishAddressesCacheInvalidation(did: string): Promise<void> {
	await publish({ action: 'addresses', did }, 'addresses invalidation', { did })
}
