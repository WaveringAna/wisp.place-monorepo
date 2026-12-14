import { describe, expect, test } from 'bun:test'
import { createWorkerGzip, type GzipWorker } from './worker-client'

/** A worker a test drives by hand: what it was sent, and a way to answer or to die. */
function fakeWorker() {
	const sent: { id: number; bytes: Uint8Array }[] = []
	const worker: GzipWorker & { terminated: boolean } = {
		onmessage: null,
		onerror: null,
		terminated: false,
		postMessage: (message) => sent.push(message),
		terminate: () => {
			worker.terminated = true
		},
	}
	return { worker, sent }
}

const bytes = (...values: number[]) => new Uint8Array(values)
/** Stands in for the real compressor on the page: marks what it was given so a test can tell who did the work. */
const onPage = async () => (input: Uint8Array) => Uint8Array.from([99, ...input])

describe('the worker compressor', () => {
	test('matches each answer to its own file, whatever order they come back in', async () => {
		const { worker, sent } = fakeWorker()
		const gzip = createWorkerGzip(() => worker, onPage)
		const first = gzip(bytes(1))
		const second = gzip(bytes(2))
		worker.onmessage?.({ data: { id: sent[1]?.id ?? -1, bytes: bytes(20) } })
		worker.onmessage?.({ data: { id: sent[0]?.id ?? -1, bytes: bytes(10) } })
		expect([await first, await second]).toEqual([bytes(10), bytes(20)])
	})

	test('a file the worker could not compress fails alone', async () => {
		const { worker, sent } = fakeWorker()
		const gzip = createWorkerGzip(() => worker, onPage)
		const bad = gzip(bytes(1))
		const good = gzip(bytes(2))
		worker.onmessage?.({ data: { id: sent[0]?.id ?? -1, error: 'could not compress the file' } })
		worker.onmessage?.({ data: { id: sent[1]?.id ?? -1, bytes: bytes(20) } })
		await expect(bad).rejects.toThrow('could not compress the file')
		expect(await good).toEqual(bytes(20))
	})

	test('where a worker cannot be started, the page compresses instead', async () => {
		let attempts = 0
		const gzip = createWorkerGzip(() => {
			attempts++
			throw new DOMException('cannot be accessed from origin null', 'SecurityError')
		}, onPage)
		expect(await gzip(bytes(1))).toEqual(bytes(99, 1))
		expect(await gzip(bytes(2))).toEqual(bytes(99, 2))
		// Not tried again for every file.
		expect(attempts).toBe(1)
	})

	test('a worker that dies hands what it owed to the page, and is not used again', async () => {
		const { worker, sent } = fakeWorker()
		let spawned = 0
		const gzip = createWorkerGzip(() => {
			spawned++
			return worker
		}, onPage)
		const owed = [gzip(bytes(1)), gzip(bytes(2))]
		worker.onerror?.(new Event('error'))
		expect(await Promise.all(owed)).toEqual([bytes(99, 1), bytes(99, 2)])
		expect(worker.terminated).toBe(true)
		expect(await gzip(bytes(3))).toEqual(bytes(99, 3))
		expect([spawned, sent.length]).toEqual([1, 2])
	})
})
