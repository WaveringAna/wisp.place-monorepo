import type { Nsid } from '@atcute/lexicons'
import { type AccountClients, ok } from './clients'

export interface ListedRecord {
	uri: string
	cid: string
	value: unknown
}

/** Up to `max` records of one collection in the account's repo, following the PDS's pages. */
export async function listRecordsUpTo({ did, pds }: AccountClients, collection: string, max: number) {
	const records: ListedRecord[] = []
	let cursor: string | undefined
	while (records.length < max) {
		const page = await ok(
			pds.get('com.atproto.repo.listRecords', {
				params: { repo: did, collection: collection as Nsid, limit: Math.min(100, max - records.length), cursor },
			}),
		)
		records.push(...page.records)
		cursor = page.cursor
		if (!cursor || page.records.length === 0) break
	}
	return records
}
