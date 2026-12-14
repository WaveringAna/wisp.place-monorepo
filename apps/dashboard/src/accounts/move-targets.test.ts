import { describe, expect, test } from 'bun:test'
import { moveLabel, moveTargets } from './move-targets'
import type { Account } from './types'

const account = (name: string, status: Account['status'] = 'ready'): Account => ({
	did: `did:plc:${name}`,
	handle: `${name}.test`,
	pds: 'https://pds.test',
	status,
})
const [ana, neko, dawn] = [account('ana'), account('neko'), account('dawn')] as const

describe('where something can move', () => {
	test('to every other account that is signed in, never its own', () => {
		expect(moveTargets([ana, neko, dawn], ana.did)).toEqual([neko, dawn])
	})

	test('not to an account that has to sign in again', () => {
		expect(moveTargets([ana, account('neko', 'expired')], ana.did)).toEqual([])
	})

	test('the button names the destination while there is only one', () => {
		expect(moveLabel([neko])).toBe('to @neko.test')
		expect(moveLabel([neko, dawn])).toBe('to account…')
		expect(moveLabel([])).toBeNull()
	})
})
