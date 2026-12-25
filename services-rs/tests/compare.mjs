// Compares the Rust services with parity.json: the responses, rows and health recorded from the
// Bun services they replaced. Each run leaves its own transcript in parity-rust.json. After a
// deliberate behavior change, review the differences before updating the fixture.
import assert from 'node:assert/strict'
import { isDeepStrictEqual } from 'node:util'

async function run(scenario) {
	const child = Bun.spawn([process.execPath, '--no-env-file', 'services-rs/tests/parity.mjs', scenario], {
		stdout: 'inherit',
		stderr: 'inherit',
	})
	assert.equal(await child.exited, 0, `${scenario} failed`)
}

const reference = await Bun.file('services-rs/tests/parity.json').json()
await run('transcript')
const observed = await Bun.file('parity-rust.json').json()
let mismatches = 0
for (const key of new Set([...Object.keys(reference), ...Object.keys(observed)])) {
	if (!isDeepStrictEqual(reference[key], observed[key])) {
		console.error({ key, expected: reference[key], received: observed[key] })
		mismatches++
	}
}
assert.equal(mismatches, 0, 'transcript mismatches')
console.log(`All ${Object.keys(reference).length} recorded observations match.`)
await run('handover')
await run('recovery')
await run('fenced')
await run('republish')
