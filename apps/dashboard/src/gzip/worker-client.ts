import type { Gzip } from './wasm-gzip'

type Answer = { id: number; bytes: Uint8Array } | { id: number; error: string }

/** As much of a Worker as this needs, so a test can stand one in. */
export interface GzipWorker {
	onmessage: ((event: { data: Answer }) => void) | null
	onerror: ((event: unknown) => void) | null
	postMessage(message: { id: number; bytes: Uint8Array }): void
	terminate(): void
}

export type AsyncGzip = (bytes: Uint8Array) => Promise<Uint8Array>

interface Job {
	bytes: Uint8Array
	resolve: (bytes: Uint8Array) => void
	reject: (error: Error) => void
}

/**
 * `gzip` that runs in a worker (gzip-worker.ts), started on first use: level 9 on a few megabytes
 * takes long enough to freeze the page. The input is copied to the worker rather than handed over,
 * because the caller goes on using it (it is hashed, and may be sent again).
 *
 * Where a worker cannot be started (a sandboxed frame, a browser set to refuse them) or dies,
 * `onPage` compresses here instead: slower to look at, same bytes.
 */
export function createWorkerGzip(spawn: () => GzipWorker, onPage: () => Promise<Gzip>): AsyncGzip {
	let worker: GzipWorker | undefined
	let workerUsable = true
	let nextId = 0
	const waiting = new Map<number, Job>()

	const compressHere = async (bytes: Uint8Array) => (await onPage())(bytes)

	/** The worker is gone for good; whatever it still owed is compressed here. */
	const giveUpOnWorker = () => {
		workerUsable = false
		worker?.terminate()
		worker = undefined
		const owed = [...waiting.values()]
		waiting.clear()
		for (const job of owed) compressHere(job.bytes).then(job.resolve, job.reject)
	}

	const start = (): GzipWorker | undefined => {
		try {
			const made = spawn()
			made.onmessage = ({ data }) => {
				const job = waiting.get(data.id)
				if (!job) return
				waiting.delete(data.id)
				if ('error' in data) job.reject(new Error(data.error))
				else job.resolve(data.bytes)
			}
			made.onerror = giveUpOnWorker
			return made
		} catch {
			workerUsable = false
			return undefined
		}
	}

	return (bytes) => {
		if (workerUsable) worker ??= start()
		const running = worker
		if (!running) return compressHere(bytes)
		return new Promise((resolve, reject) => {
			const id = nextId++
			waiting.set(id, { bytes, resolve, reject })
			running.postMessage({ id, bytes })
		})
	}
}
