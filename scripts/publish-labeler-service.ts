#!/usr/bin/env bun
/**
 * Publishes the moderation account's `app.bsky.labeler.service` record, which tells apps what our
 * labels mean. The record lives in apps/labeler/src/service-record.ts.
 *
 *   bun scripts/publish-labeler-service.ts             dry run: what differs from what is published
 *   WISP_MODERATION_PASSWORD=… bun scripts/publish-labeler-service.ts --publish
 *
 * Like publish-permission-sets, it only replaces the version it compared against.
 */
import { LABELER_DID, LABELER_SERVICE, labelerServiceRecord } from '../apps/labeler/src/service-record'
import {
	diffJson,
	fetchPublished,
	type PlannedRecord,
	type PublishedRecord,
	publish,
	resolvePds,
} from './publish-permission-sets'

const HOME = { repo: LABELER_DID, collection: LABELER_SERVICE }

/** What publishing would do. The record keeps the date it was first made. */
export const planLabelerService = (published: PublishedRecord | null, now: string): PlannedRecord => {
	const { createdAt } = (published?.value ?? {}) as { createdAt?: string }
	const record = labelerServiceRecord(createdAt ?? now)
	const diff = diffJson(published?.value, record)
	const action = published === null ? 'create' : diff.length === 0 ? 'unchanged' : 'update'
	return { nsid: 'self', action, record, swapRecord: published?.cid ?? null, diff }
}

const main = async () => {
	const args = process.argv.slice(2)
	const unknown = args.filter((arg) => arg !== '--publish')
	if (unknown.length > 0) throw new Error(`unknown argument: ${unknown.join(' ')}`)
	const pds = await resolvePds(LABELER_DID, process.env.WISP_PLC_DIRECTORY_URL || 'https://plc.directory', fetch)
	const plan = planLabelerService(await fetchPublished(pds, 'self', fetch, HOME), new Date().toISOString())
	console.log(`${LABELER_SERVICE} in ${LABELER_DID} at ${pds}: ${plan.action}`)
	if (plan.diff.length > 0) console.log(plan.diff.join('\n'))
	if (!args.includes('--publish')) {
		console.log('\ndry run: nothing published. Pass --publish to write the record.')
		return
	}
	const password = process.env.WISP_MODERATION_PASSWORD
	if (!password) throw new Error(`WISP_MODERATION_PASSWORD must hold the password of ${LABELER_DID}`)
	const written = await publish(pds, password, [plan], fetch, HOME)
	console.log(written.length > 0 ? '\npublished' : '\nnothing to publish')
}

if (import.meta.main) {
	main().catch((error: unknown) => {
		console.error(error instanceof Error ? error.message : error)
		process.exit(1)
	})
}
