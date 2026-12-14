import { describe, expect, test } from 'bun:test'
import { actorAmong, nextScope, scopeAmong } from './scope'
import type { Account } from './types'

const account = (name: string, status: Account['status'] = 'ready'): Account => ({
	did: `did:plc:${name}`,
	handle: `${name}.test`,
	pds: 'https://pds.test',
	status,
})
const [ana, neko, dawn] = [account('ana'), account('neko'), account('dawn')] as const

describe('scope', () => {
	test('with one account there is nothing to choose, whatever was stored', () => {
		expect(scopeAmong(ana.did, [ana])).toBe('all')
		expect(scopeAmong('all', [ana])).toBe('all')
	})

	test('a stored scope applies while its account is signed in, and means everyone once it is not', () => {
		expect(scopeAmong(neko.did, [ana, neko])).toBe(neko.did)
		expect(scopeAmong(dawn.did, [ana, neko])).toBe('all')
	})

	test('the a key steps everyone, each account in turn, then everyone again', () => {
		const accounts = [ana, neko, dawn]
		const steps = [nextScope('all', accounts)]
		for (let step = 0; step < 3; step++) steps.push(nextScope(steps.at(-1) ?? 'all', accounts))
		expect(steps).toEqual([ana.did, neko.did, dawn.did, 'all'])
	})

	test('a scope that has gone stale steps back to everyone', () => {
		expect(nextScope('did:plc:gone', [ana, neko])).toBe('all')
	})

	test('an account that has to sign in again is never shown on its own', () => {
		const expired = account('neko', 'expired')
		expect(scopeAmong(expired.did, [ana, expired, dawn])).toBe('all')
		expect(nextScope(ana.did, [ana, expired, dawn])).toBe(dawn.did)
	})
})

describe('who a form acts as', () => {
	test('the account in scope, over whoever was used last', () => {
		expect(actorAmong(neko.did, ana.did, [ana, neko])).toBe(neko)
	})

	test('while listing everyone: the one last used, else the first', () => {
		expect(actorAmong('all', neko.did, [ana, neko])).toBe(neko)
		expect(actorAmong('all', null, [ana, neko])).toBe(ana)
		expect(actorAmong('all', 'did:plc:gone', [ana, neko])).toBe(ana)
	})

	test('never an account that has to sign in again', () => {
		const expired = account('neko', 'expired')
		expect(actorAmong(expired.did, expired.did, [ana, expired])).toBe(ana)
		expect(actorAmong('all', null, [expired])).toBeUndefined()
	})
})
