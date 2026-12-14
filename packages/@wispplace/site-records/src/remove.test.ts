import { describe, expect, test } from 'bun:test'
import { deploySite } from './deploy'
import { RepoError } from './ports'
import { removeSite } from './remove'
import { newRepo, nodeCodec, siteFile } from './test-support'

const SITE = 'site'
const icons = () =>
	Array.from({ length: 600 }, (_, index) =>
		siteFile(`icons/${index}-${'x'.repeat(80)}.svg`, `${index}`, 'image/svg+xml'),
	)

describe('removeSite', () => {
	test('deletes the root first, then every owned SubFS record, then settings', async () => {
		const repo = newRepo()
		await deploySite({ repo, codec: nodeCodec, siteName: SITE, files: icons() })
		await deploySite({ repo, codec: nodeCodec, siteName: 'other', files: icons() })
		await repo.putRecord('place.wisp.settings', SITE, {
			$type: 'place.wisp.settings',
			directoryListing: true,
			cleanUrls: false,
		})
		const owned = repo.rkeys('place.wisp.subfs').length / 2
		const rootCid = repo.records.get(`place.wisp.fs/${SITE}`)!.cid

		const result = await removeSite({ repo, siteName: SITE })
		expect(result).toEqual({ existed: true, subfsDeleted: owned, subfsFailed: 0, settingsRemoved: true })
		const deletes = repo.callsOf('deleteRecord')
		expect(deletes[0]).toMatchObject({ collection: 'place.wisp.fs', rkey: SITE, swapRecord: rootCid })
		expect(deletes[deletes.length - 1]).toMatchObject({ collection: 'place.wisp.settings', rkey: SITE })
		expect(repo.rkeys('place.wisp.fs')).toEqual(['other'])
		expect(repo.rkeys('place.wisp.subfs')).toHaveLength(owned)
		expect(repo.value('place.wisp.settings', SITE)).toBeUndefined()
	})

	test('never deletes SubFS records in another repo or with malformed subjects', async () => {
		const repo = newRepo()
		const subject = (uri: string) => ({
			name: uri.slice(-4),
			node: { $type: 'place.wisp.fs#subfs', type: 'subfs', subject: uri, flat: true },
		})
		await repo.putRecord('place.wisp.fs', SITE, {
			$type: 'place.wisp.fs',
			site: SITE,
			root: {
				type: 'directory',
				entries: [
					subject('at://did:plc:someoneelse/place.wisp.subfs/same'),
					subject(`at://${repo.did}/place.wisp.subfs/same?q`),
				],
			},
			createdAt: 'x',
		})
		await removeSite({ repo, siteName: SITE })
		expect(repo.callsOf('deleteRecord').map((call) => call.collection)).toEqual([
			'place.wisp.fs',
			'place.wisp.settings',
		])
	})

	test('is idempotent for a site that is not there', async () => {
		const repo = newRepo()
		expect(await removeSite({ repo, siteName: SITE })).toEqual({
			existed: false,
			subfsDeleted: 0,
			subfsFailed: 0,
			settingsRemoved: true,
		})
	})

	test('fails with conflict when the site changed after it was read, deleting nothing', async () => {
		const repo = newRepo()
		await deploySite({ repo, codec: nodeCodec, siteName: SITE, files: icons() })
		repo.intercept = async (call) => {
			if (call.op === 'deleteRecord' && call.collection === 'place.wisp.fs') {
				repo.intercept = undefined
				await repo.putRecord('place.wisp.fs', SITE, {
					$type: 'place.wisp.fs',
					site: SITE,
					root: { type: 'directory', entries: [] },
					createdAt: 'y',
				})
			}
		}
		const subfs = repo.rkeys('place.wisp.subfs')
		await expect(removeSite({ repo, siteName: SITE })).rejects.toMatchObject({ kind: 'conflict', step: 'delete_root' })
		expect(repo.rkeys('place.wisp.subfs')).toEqual(subfs)
	})

	test('an unreadable root is still deleted; SubFS and settings failures are warnings', async () => {
		const repo = newRepo()
		await deploySite({ repo, codec: nodeCodec, siteName: SITE, files: icons() })
		const warnings: string[] = []
		repo.intercept = (call) => {
			if (call.op === 'deleteRecord' && call.collection !== 'place.wisp.fs') throw new RepoError({ status: 500 })
		}
		const result = await removeSite({ repo, siteName: SITE, onWarning: (warning) => warnings.push(warning.kind) })
		expect(result.subfsFailed).toBeGreaterThan(0)
		expect(result.settingsRemoved).toBe(false)
		expect(warnings).toContain('subfs_delete_failed')
		expect(warnings).toContain('settings_delete_failed')

		const unreadable = newRepo()
		await deploySite({ repo: unreadable, codec: nodeCodec, siteName: SITE, files: [siteFile('a.txt', 'a')] })
		unreadable.intercept = (call) => {
			if (call.op === 'getRecord') throw new RepoError({ status: 500 })
		}
		const kinds: string[] = []
		const removed = await removeSite({
			repo: unreadable,
			siteName: SITE,
			onWarning: (warning) => kinds.push(warning.kind),
		})
		expect(removed.existed).toBe(false)
		expect(kinds).toEqual(['site_record_unreadable'])
		expect(unreadable.rkeys('place.wisp.fs')).toEqual([])
	})

	test('can leave settings alone', async () => {
		const repo = newRepo()
		await repo.putRecord('place.wisp.settings', SITE, {
			$type: 'place.wisp.settings',
			directoryListing: true,
			cleanUrls: false,
		})
		await removeSite({ repo, siteName: SITE, settings: false })
		expect(repo.value('place.wisp.settings', SITE)).toBeDefined()
	})
})
