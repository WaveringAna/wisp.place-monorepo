import { describe, expect, test } from 'bun:test'
import { pointsToAnotherOwner } from './dns-verification-schedule'

// A custom domain moves only once its _wisp TXT record names the recipient, and
// during the move the record may name both accounts. Whichever account owns the
// row then, such a record must verify for it and must not read as a lost domain.
describe('a TXT record naming both accounts during a transfer', () => {
	const sender = 'did:plc:sender'
	const recipient = 'did:plc:recipient'
	const bothNamed = (owner: string) => ({
		// verifyDomainOwnership's answer: verified when any record equals the owner's DID.
		verified: [sender, recipient].includes(owner),
		warning: 'Multiple TXT records found',
		found: { txt: [sender, recipient] },
	})

	test('verifies for either owner, so the worker never treats it as changed hands', () => {
		for (const owner of [sender, recipient]) {
			expect(bothNamed(owner).verified).toBe(true)
			expect(pointsToAnotherOwner(bothNamed(owner), owner)).toBe(false)
		}
	})

	test('a record naming only the other account still reads as changed hands', () => {
		expect(pointsToAnotherOwner({ verified: false, found: { txt: [recipient] } }, sender)).toBe(true)
	})
})
