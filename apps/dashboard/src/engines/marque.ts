import type { Did } from '@atcute/lexicons'
import {
	applyMarqueDns,
	MARQUE_DOMAIN_COLLECTION,
	type MarqueApplyResult,
	type MarquePorts,
	type MarqueStatus,
	marqueStatus,
	type StoredZone,
} from '@wispplace/atproto-utils/marque-dns'
import { MARQUE_DNS_COLLECTION } from '@wispplace/constants/oauth-scopes'
import { type AccountClients, ok } from '../api/clients'
import { isXrpcError } from '../api/errors'
import type { CustomDomain } from '../model/domains'

/** The nameservers a domain delegates to right now. */
export type NameserverLookup = (apex: string) => Promise<string[]>

/** Marque setup against the account's own repo, where marque.at keeps its domains and zones. */
export const marquePorts = ({ did, pds }: AccountClients, liveNameservers: NameserverLookup): MarquePorts => ({
	ownedDomains: async () => {
		const { records } = await ok(
			pds.get('com.atproto.repo.listRecords', {
				params: { repo: did, collection: MARQUE_DOMAIN_COLLECTION, limit: 100 },
			}),
		)
		return records.flatMap(({ value }) => {
			const record = value as { domain?: unknown; nameServers?: unknown }
			if (typeof record.domain !== 'string' || !Array.isArray(record.nameServers)) return []
			return [{ domain: record.domain, nameServers: record.nameServers.filter((ns) => typeof ns === 'string') }]
		})
	},
	liveNameservers,
	getZone: async (apex) => {
		try {
			const record = await ok(
				pds.get('com.atproto.repo.getRecord', {
					params: { repo: did, collection: MARQUE_DNS_COLLECTION, rkey: apex },
				}),
			)
			const value = record.value as StoredZone['value']
			return record.cid && Array.isArray(value.records) ? { cid: record.cid, value } : null
		} catch (error) {
			if (isXrpcError(error, 'RecordNotFound')) return null
			throw error
		}
	},
	putZone: async (apex, value, swapCid) => {
		try {
			await ok(
				pds.post('com.atproto.repo.putRecord', {
					input: { repo: did, collection: MARQUE_DNS_COLLECTION, rkey: apex, record: value, swapRecord: swapCid },
				}),
			)
			return true
		} catch (error) {
			if (isXrpcError(error, 'InvalidSwap')) return false
			throw error
		}
	},
})

/** The records a custom domain needs, in the shape marque setup takes. */
const target = (domain: CustomDomain): { domain: string; did: Did; target: string } => ({
	domain: domain.domain.toLowerCase(),
	did: domain.did,
	target: domain.cnameTarget,
})

/** Whether marque.at serves this domain's dns from a zone the account can write, and what is in the way. */
export const marqueStatusFor = (ports: MarquePorts, domain: CustomDomain): Promise<MarqueStatus> =>
	marqueStatus(ports, target(domain))

/** Adds the domain's CNAME and ownership TXT to its marque zone, leaving every other record as it was. */
export const setUpMarque = (ports: MarquePorts, domain: CustomDomain, replace: boolean): Promise<MarqueApplyResult> =>
	applyMarqueDns(ports, target(domain), replace)
