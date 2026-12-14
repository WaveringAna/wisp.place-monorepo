import { loadGzip } from './index'
import { type AsyncGzip, createWorkerGzip, type GzipWorker } from './worker-client'

/** Where the build put gzip-worker.ts (build.ts builds it first and names it here). */
declare const __GZIP_WORKER_URL__: string

/** The page's compressor: the worker the build shipped, or this thread where it cannot run. */
export const pageGzip = (): AsyncGzip =>
	createWorkerGzip(() => new Worker(__GZIP_WORKER_URL__, { type: 'module' }) as unknown as GzipWorker, loadGzip)
