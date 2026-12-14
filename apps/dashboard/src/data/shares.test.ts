import { describe, expect, test } from 'bun:test'
import { ok } from '../api/clients'
import { uploadPrivate } from '../engines/deploy'
import { ANA, createWorld, NEKO } from '../engines/test-world'
import { createShare, revokeShare } from './shares'

const withPrivateSite = async () => {
	const world = createWorld()
	const { siteId } = await uploadPrivate({
		clients: world.ana,
		name: 'press kit',
		files: [new File(['<h1>kit</h1>'], 'index.html', { type: 'text/html' })],
	})
	const list = async () =>
		(await ok(world.ana.wisp.get('place.wisp.v2.privateSite.listShares', { params: { siteId } }))).shares
	return { world, siteId, list }
}

describe('share links', () => {
	test('a link for anyone carries no account', async () => {
		const { world, siteId, list } = await withPrivateSite()
		const url = await createShare(world.ana, world.network.sessions, { siteId, label: ' press ', account: '' })
		expect(url).toMatch(/^https:\/\/wisp\.place\/p\//)
		expect(await list()).toMatchObject([{ label: 'press', status: 'active' }])
		expect((await list())[0]?.audienceDid).toBeUndefined()
		expect(world.state.privateSites.get(siteId)?.shareCount).toBe(1)
	})

	test('a link for one account is made for whoever holds that handle', async () => {
		const { world, siteId, list } = await withPrivateSite()
		await createShare(world.ana, world.network.sessions, { siteId, label: '', account: '@neko.test' })
		expect((await list())[0]?.audienceDid).toBe(NEKO)
	})

	test('a handle nobody holds makes no link', async () => {
		const { world, siteId, list } = await withPrivateSite()
		const failure = createShare(world.ana, world.network.sessions, { siteId, label: '', account: 'nobody.test' })
		await expect(failure).rejects.toThrow('no account found for @nobody.test')
		expect(await list()).toEqual([])
	})

	test('revoking ends the link and only its owner can', async () => {
		const { world, siteId, list } = await withPrivateSite()
		await createShare(world.ana, world.network.sessions, { siteId, label: '', account: '' })
		const [share] = await list()
		if (!share) throw new Error('the share was not listed')
		await expect(revokeShare(world.neko, siteId, share.shareId)).rejects.toThrow()
		await revokeShare(world.ana, siteId, share.shareId)
		expect(await list()).toMatchObject([{ shareId: share.shareId, status: 'revoked' }])
		expect(world.state.privateSites.get(siteId)?.shareCount).toBe(0)
		expect(world.state.privateSites.get(siteId)?.did).toBe(ANA)
	})
})
