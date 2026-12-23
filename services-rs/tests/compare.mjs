import assert from 'node:assert/strict'
import { isDeepStrictEqual } from 'node:util'

async function run(worker, edge, ...options) {
	const child = Bun.spawn(
		[process.execPath, '--no-env-file', 'services-rs/tests/parity.mjs', worker, edge, ...options],
		{
			stdout: 'inherit',
			stderr: 'inherit',
		},
	)
	assert.equal(await child.exited, 0, `${worker} firehose and ${edge} hosting failed`)
	if (options.length) return
	const mode = worker === edge ? worker : `${worker}-${edge}`
	return Bun.file(`parity-${mode}.json`).json()
}

const reference = await run('bun', 'bun')
let mismatches = 0
for (const [worker, edge] of [
	['rust', 'bun'],
	['bun', 'rust'],
	['rust', 'rust'],
]) {
	const observed = await run(worker, edge)
	for (const key of new Set([...Object.keys(reference), ...Object.keys(observed)])) {
		if (!isDeepStrictEqual(reference[key], observed[key])) {
			console.error({ worker, edge, key, expected: reference[key], received: observed[key] })
			mismatches++
		}
	}
}
assert.equal(mismatches, 0, 'service compatibility mismatches')
console.log(`All four service combinations agree on ${Object.keys(reference).length} observations.`)
await run('bun', 'rust', 'handover')
await run('rust', 'bun', 'handover')
await run('rust', 'rust', 'recovery')
await run('rust', 'rust', 'fenced')
