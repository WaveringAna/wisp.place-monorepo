import { describe, expect, test } from 'bun:test'
import type { Account } from '../accounts/types'
import { groupByAccount } from './groups'

const account = (name: string, status: Account['status'] = 'ready'): Account => ({
	did: `did:plc:${name}`,
	handle: `${name}.test`,
	pds: 'https://pds.test',
	status,
})
const [ana, neko, dawn] = [account('ana'), account('neko'), account('dawn', 'expired')] as const
const row = (owner: Account, name: string) => ({ did: owner.did, name })

describe('grouping a combined list by account', () => {
	test('keeps the order accounts signed in and the order rows arrived within each', () => {
		const rows = [row(neko, 'zine'), row(ana, 'blog'), row(neko, 'docs'), row(ana, 'fable')]
		const groups = groupByAccount([ana, neko], { waiting: [], failed: [] }, rows)
		expect(groups.map((group) => [group.account.handle, group.rows.map((entry) => entry.name), group.state])).toEqual([
			['ana.test', ['blog', 'fable'], 'ready'],
			['neko.test', ['zine', 'docs'], 'ready'],
		])
	})

	test('an account with nothing still has its group, so it can be seen and moved to', () => {
		const groups = groupByAccount([ana, neko], { waiting: [], failed: [] }, [row(ana, 'blog')])
		expect(groups[1]).toMatchObject({ rows: [], state: 'ready' })
	})

	test('each account says for itself whether it is loading or failed', () => {
		const error = new Error('pds down')
		const groups = groupByAccount([ana, neko], { waiting: [ana], failed: [{ account: neko, error }] }, [])
		expect(groups.map((group) => group.state)).toEqual(['loading', 'failed'])
		expect(groups[1]?.error).toBe(error)
	})

	test('an account that has to sign in again has no group: the pane says so above the lists instead', () => {
		expect(groupByAccount([ana, dawn], { waiting: [], failed: [] }, []).map((group) => group.account)).toEqual([ana])
	})
})
