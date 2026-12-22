import { createWriteStream, existsSync } from 'node:fs'
import { mkdir, open, readdir, readFile, rename, rm, rmdir, stat, unlink, writeFile } from 'node:fs/promises'
import { dirname, join, relative, resolve, sep } from 'node:path'
import { pipeline } from 'node:stream/promises'
import type {
	StagedTierWrite,
	StorageMetadata,
	StorageTier,
	TierGetResult,
	TierStats,
	TierStreamResult,
} from '../types/index.js'
import { encodeKey } from '../utils/path-encoding.js'

/** Cache-root directories that hold in-progress work, never keys. */
const INVALIDATED_DIRECTORY = '.invalidated'
const STAGING_DIRECTORY = '.staging'
const INTERNAL_DIRECTORIES = new Set([INVALIDATED_DIRECTORY, STAGING_DIRECTORY])

function getErrnoCode(error: unknown): string | undefined {
	if (typeof error !== 'object' || error === null) return undefined
	const maybeCode = (error as { code?: unknown }).code
	return typeof maybeCode === 'string' ? maybeCode : undefined
}

/**
 * Eviction policy for disk tier when size limit is reached.
 */
export type EvictionPolicy = 'lru' | 'fifo' | 'size'

/**
 * Configuration for DiskStorageTier.
 */
export interface DiskStorageTierConfig {
	/**
	 * Directory path where files will be stored.
	 *
	 * @remarks
	 * Created automatically if it doesn't exist.
	 * Files are stored as: `{directory}/{encoded-key}`
	 * Metadata is stored as: `{directory}/{encoded-key}.meta`
	 */
	directory: string

	/**
	 * Optional maximum size in bytes.
	 *
	 * @remarks
	 * When this limit is reached, files are evicted according to the eviction policy.
	 * If not set, no size limit is enforced (grows unbounded).
	 */
	maxSizeBytes?: number

	/**
	 * Eviction policy when maxSizeBytes is reached.
	 *
	 * @defaultValue 'lru'
	 *
	 * @remarks
	 * - 'lru': Evict least-recently-accessed files (based on metadata.lastAccessed)
	 * - 'fifo': Evict oldest files (based on metadata.createdAt)
	 * - 'size': Evict largest files first
	 */
	evictionPolicy?: EvictionPolicy

	/**
	 * Whether to encode colons in keys as %3A.
	 *
	 * @defaultValue true on Windows, false on Unix/macOS
	 *
	 * @remarks
	 * Colons are invalid in Windows filenames but allowed on Unix.
	 * Set to false to preserve colons for human-readable paths on Unix systems.
	 * Set to true on Windows or for cross-platform compatibility.
	 *
	 * @example
	 * ```typescript
	 * // Unix with readable paths
	 * new DiskStorageTier({ directory: './cache', encodeColons: false })
	 * // Result: cache/did:plc:abc123/site/index.html
	 *
	 * // Windows or cross-platform
	 * new DiskStorageTier({ directory: './cache', encodeColons: true })
	 * // Result: cache/did%3Aplc%3Aabc123/site/index.html
	 * ```
	 */
	encodeColons?: boolean

	/**
	 * Interval in milliseconds for automatic garbage collection of expired entries.
	 *
	 * @remarks
	 * When set, a periodic sweep deletes entries whose TTL has expired,
	 * reclaiming disk space. Call `dispose()` to stop the interval.
	 */
	gcIntervalMs?: number
}

/**
 * Filesystem-based storage tier.
 *
 * @remarks
 * - Stores data files and `.meta` JSON files side-by-side
 * - Keys are encoded to be filesystem-safe
 * - Human-readable file structure for debugging
 * - Optional size-based eviction with configurable policy
 * - Zero external dependencies (uses Node.js fs APIs)
 *
 * File structure:
 * ```
 * cache/
 * ├── user%3A123/
 * │	 ├── profile					# Data file (encoded key)
 * │	 └── profile.meta			# Metadata JSON
 * └── did%3Aplc%3Aabc/
 *		 └── site/
 *				 ├── index.html
 *				 └── index.html.meta
 * ```
 *
 * @example
 * ```typescript
 * const tier = new DiskStorageTier({
 *	 directory: './cache',
 *	 maxSizeBytes: 10 * 1024 * 1024 * 1024, // 10GB
 *	 evictionPolicy: 'lru',
 * });
 *
 * await tier.set('key', data, metadata);
 * const retrieved = await tier.get('key');
 * ```
 */
export class DiskStorageTier implements StorageTier {
	private metadataIndex = new Map<string, { size: number; createdAt: Date; lastAccessed: Date; ttl?: Date }>()
	private currentSize = 0
	private readonly encodeColons: boolean
	private readonly initialization: Promise<void>
	private mutationQueue: Promise<void> = Promise.resolve()
	private gcTimer: ReturnType<typeof setInterval> | null = null

	constructor(private config: DiskStorageTierConfig) {
		if (!config.directory) {
			throw new Error('directory is required')
		}
		if (config.maxSizeBytes !== undefined && config.maxSizeBytes <= 0) {
			throw new Error('maxSizeBytes must be positive')
		}

		// Default: encode colons on Windows, preserve on Unix/macOS
		const platform = process.platform
		this.encodeColons = config.encodeColons ?? platform === 'win32'
		this.initialization = this.initialize()

		if (config.gcIntervalMs) {
			this.gcTimer = setInterval(() => void this.gc(), config.gcIntervalMs)
			if (this.gcTimer.unref) this.gcTimer.unref()
		}
	}

	/**
	 * Create the cache directory, remove stale invalidation work, and build the
	 * in-memory index before any public operation can observe or mutate it.
	 */
	private async initialize(): Promise<void> {
		await this.ensureDirectory()
		await rm(join(resolve(this.config.directory), INVALIDATED_DIRECTORY), { recursive: true, force: true })
		await rm(join(resolve(this.config.directory), STAGING_DIRECTORY), { recursive: true, force: true })
		this.metadataIndex.clear()
		this.currentSize = 0
		await this.rebuildIndex()
		// Enforce the cap for entries written before this process rebuilt its index.
		await this.evictIfNeeded(0)
	}

	/**
	 * Serialize filesystem mutations that also change the shared size/index state.
	 *
	 * @param operation Mutation to run after initialization and earlier mutations
	 * @returns The mutation result
	 */
	private async withMutation<T>(operation: () => Promise<T>): Promise<T> {
		const previous = this.mutationQueue
		let release!: () => void
		const current = new Promise<void>((resolve) => {
			release = resolve
		})
		this.mutationQueue = current

		await previous
		try {
			await this.initialization
			return await operation()
		} finally {
			release()
		}
	}

	private async rebuildIndex(): Promise<void> {
		if (!existsSync(this.config.directory)) {
			return
		}

		await this.rebuildIndexRecursive(this.config.directory)
	}

	/**
	 * Recursively rebuild index from a directory and its subdirectories.
	 */
	private async rebuildIndexRecursive(dir: string): Promise<void> {
		const entries = await readdir(dir, { withFileTypes: true })

		for (const entry of entries) {
			const fullPath = join(dir, entry.name)

			if (entry.isDirectory()) {
				if (INTERNAL_DIRECTORIES.has(entry.name)) continue
				await this.rebuildIndexRecursive(fullPath)
			} else if (!entry.name.endsWith('.meta')) {
				try {
					const metaPath = `${fullPath}.meta`
					const metaContent = await readFile(metaPath, 'utf-8')
					const metadata = JSON.parse(metaContent) as StorageMetadata
					const fileStats = await stat(fullPath)

					this.metadataIndex.set(metadata.key, {
						size: fileStats.size,
						createdAt: new Date(metadata.createdAt),
						lastAccessed: new Date(metadata.lastAccessed),
						...(metadata.ttl && { ttl: new Date(metadata.ttl) }),
					})

					this.currentSize += fileStats.size
				} catch {}
			}
		}
	}

	async get(key: string): Promise<Uint8Array | null> {
		await this.initialization
		const filePath = this.getFilePath(key)

		try {
			const data = await readFile(filePath)
			return new Uint8Array(data)
		} catch (error) {
			const code = getErrnoCode(error)
			if (code === 'ENOENT' || code === 'ENOTDIR' || code === 'EISDIR') {
				return null
			}
			throw error
		}
	}

	/**
	 * Retrieve data and metadata together in a single operation.
	 *
	 * @param key - The key to retrieve
	 * @returns The data and metadata, or null if not found
	 *
	 * @remarks
	 * Reads data and metadata files in parallel for better performance.
	 */
	async getWithMetadata(key: string): Promise<TierGetResult | null> {
		await this.initialization
		const filePath = this.getFilePath(key)
		const metaPath = this.getMetaPath(key)

		try {
			// Read data and metadata in parallel
			const [dataBuffer, metaContent] = await Promise.all([readFile(filePath), readFile(metaPath, 'utf-8')])

			if (!metaContent.trim()) {
				return null
			}
			const metadata = JSON.parse(metaContent) as StorageMetadata

			// Convert date strings back to Date objects
			metadata.createdAt = new Date(metadata.createdAt)
			metadata.lastAccessed = new Date(metadata.lastAccessed)
			if (metadata.ttl) {
				metadata.ttl = new Date(metadata.ttl)
			}

			return { data: dataBuffer, metadata }
		} catch (error) {
			const code = getErrnoCode(error)
			if (code === 'ENOENT' || code === 'ENOTDIR' || code === 'EISDIR') {
				return null
			}
			if (error instanceof SyntaxError) {
				return null
			}
			throw error
		}
	}

	/**
	 * Retrieve data as a readable stream with metadata.
	 *
	 * @param key - The key to retrieve
	 * @returns A readable stream and metadata, or null if not found
	 *
	 * @remarks
	 * Use this for large files to avoid loading entire content into memory.
	 * The stream must be consumed or destroyed by the caller.
	 */
	async getStream(key: string): Promise<TierStreamResult | null> {
		await this.initialization
		const filePath = this.getFilePath(key)
		const metaPath = this.getMetaPath(key)

		try {
			// Read metadata first to verify file exists
			const metaContent = await readFile(metaPath, 'utf-8')
			if (!metaContent.trim()) {
				return null
			}
			const metadata = JSON.parse(metaContent) as StorageMetadata

			// Convert date strings back to Date objects
			metadata.createdAt = new Date(metadata.createdAt)
			metadata.lastAccessed = new Date(metadata.lastAccessed)
			if (metadata.ttl) {
				metadata.ttl = new Date(metadata.ttl)
			}

			// Open before returning the stream. A cache invalidation can unlink the
			// path after metadata is read; retaining this descriptor makes a valid
			// result readable instead of exposing a delayed ENOENT on the stream.
			const fileHandle = await open(filePath, 'r')
			try {
				// Guard against directories being treated as files (causes EISDIR at read time).
				const dataStat = await fileHandle.stat()
				if (!dataStat.isFile()) {
					await fileHandle.close()
					return null
				}

				// The stream owns and closes this descriptor when the consumer is done.
				const stream = fileHandle.createReadStream({ autoClose: true })
				return { stream, metadata }
			} catch (error) {
				await fileHandle.close().catch(() => {})
				throw error
			}
		} catch (error) {
			const code = getErrnoCode(error)
			if (code === 'ENOENT' || code === 'ENOTDIR' || code === 'EISDIR') {
				return null
			}
			if (error instanceof SyntaxError) {
				return null
			}
			throw error
		}
	}

	/**
	 * Store data from a readable stream.
	 *
	 * @param key - The key to store under
	 * @param stream - Readable stream of data to store
	 * @param metadata - Metadata to store alongside the data
	 *
	 * @remarks
	 * Use this for large files to avoid loading entire content into memory.
	 * The stream will be fully consumed by this operation.
	 */
	async setStream(key: string, stream: NodeJS.ReadableStream, metadata: StorageMetadata): Promise<void> {
		await this.withMutation(() => this.setStreamUnlocked(key, stream, metadata))
	}

	private async setStreamUnlocked(
		key: string,
		stream: NodeJS.ReadableStream,
		metadata: StorageMetadata,
	): Promise<void> {
		const filePath = this.getFilePath(key)
		const metaPath = this.getMetaPath(key)

		if (this.exceedsSizeLimit(metadata.size)) {
			// Drain the caller's stream so sibling tier writes can still complete, then
			// remove an older value for this key without evicting unrelated entries.
			await this.discardStream(stream)
			await this.deleteUnlocked(key)
			return
		}

		const existingEntry = this.metadataIndex.get(key)
		if (existingEntry) {
			this.currentSize -= existingEntry.size
			this.metadataIndex.delete(key)
		}

		if (this.config.maxSizeBytes) {
			await this.evictIfNeeded(metadata.size)
		}

		// Eviction may have removed this newly empty nested directory.
		const dir = dirname(filePath)
		if (!existsSync(dir)) {
			await mkdir(dir, { recursive: true })
		}

		try {
			// Write metadata first atomically so readers never observe partial JSON.
			if (!(await this.writeMetadataAtomically(metaPath, metadata))) return

			const writeStream = createWriteStream(filePath)
			await pipeline(stream, writeStream)
		} catch (error) {
			// A failed stream may leave a truncated data file. Remove both halves so
			// the cache cannot serve mismatched data and metadata after the failure.
			await Promise.all([unlink(filePath).catch(() => {}), unlink(metaPath).catch(() => {})])
			throw error
		}

		const storedSize = (await stat(filePath)).size
		if (this.exceedsSizeLimit(storedSize)) {
			await Promise.all([unlink(filePath).catch(() => {}), unlink(metaPath).catch(() => {})])
			await this.cleanupEmptyDirectories(dirname(filePath))
			return
		}
		if (this.config.maxSizeBytes) {
			await this.evictIfNeeded(storedSize)
		}
		this.metadataIndex.set(key, {
			size: storedSize,
			createdAt: metadata.createdAt,
			lastAccessed: metadata.lastAccessed,
			...(metadata.ttl && { ttl: metadata.ttl }),
		})
		this.currentSize += storedSize
	}

	async set(key: string, data: Uint8Array, metadata: StorageMetadata): Promise<void> {
		await this.withMutation(() => this.setUnlocked(key, data, metadata))
	}

	private async setUnlocked(key: string, data: Uint8Array, metadata: StorageMetadata): Promise<void> {
		await this.storeUnlocked(key, metadata, data.byteLength, (filePath) => writeFile(filePath, data))
	}

	/**
	 * Replace a key's entry with `size` bytes that `writeData` puts at its data path.
	 * The caller holds the mutation lock.
	 */
	private async storeUnlocked(
		key: string,
		metadata: StorageMetadata,
		size: number,
		writeData: (filePath: string) => Promise<void>,
	): Promise<void> {
		const filePath = this.getFilePath(key)
		const metaPath = this.getMetaPath(key)

		if (this.exceedsSizeLimit(size)) {
			// Preserve unrelated cached entries, but never serve a stale value for a
			// key whose replacement is too large for this tier.
			await this.deleteUnlocked(key)
			return
		}

		const existingEntry = this.metadataIndex.get(key)
		if (existingEntry) {
			this.currentSize -= existingEntry.size
			this.metadataIndex.delete(key)
		}

		if (this.config.maxSizeBytes) {
			await this.evictIfNeeded(size)
		}

		// Eviction may have removed this newly empty nested directory.
		const dir = dirname(filePath)
		if (!existsSync(dir)) {
			await mkdir(dir, { recursive: true })
		}

		try {
			if (!(await this.writeMetadataAtomically(metaPath, metadata))) return
			await writeData(filePath)
		} catch (error) {
			// Do not recreate a directory that an external invalidation removed. The
			// entry stays absent and will be re-fetched from the source of truth.
			await Promise.all([unlink(filePath).catch(() => {}), unlink(metaPath).catch(() => {})])
			if (getErrnoCode(error) === 'ENOENT') return
			throw error
		}

		this.metadataIndex.set(key, {
			size,
			createdAt: metadata.createdAt,
			lastAccessed: metadata.lastAccessed,
			...(metadata.ttl && { ttl: metadata.ttl }),
		})
		this.currentSize += size
	}

	/**
	 * Stage a write in a private file under the cache root and publish it with
	 * one rename on commit, so readers never observe a partial object.
	 *
	 * @param key - The key the staged bytes will be stored under
	 * @param metadata - Metadata stored when the write commits
	 * @returns A staged write; abandoned staging files are removed on startup
	 */
	async stageWrite(key: string, metadata: StorageMetadata): Promise<StagedTierWrite> {
		await this.initialization
		// Reject an invalid key before any bytes are staged for it.
		this.getFilePath(key)
		const stagingDirectory = join(resolve(this.config.directory), STAGING_DIRECTORY)
		await mkdir(stagingDirectory, { recursive: true })
		const stagedPath = join(stagingDirectory, `${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`)
		const handle = await open(stagedPath, 'wx', 0o600)
		let settled = false
		const settle = async (): Promise<boolean> => {
			if (settled) return false
			settled = true
			await handle.close().catch(() => {})
			return true
		}

		return {
			write: async (chunk) => {
				for (let offset = 0; offset < chunk.byteLength; ) {
					const { bytesWritten } = await handle.write(chunk, offset)
					offset += bytesWritten
				}
			},
			commit: async () => {
				if (!(await settle())) return
				try {
					const { size } = await stat(stagedPath)
					await this.withMutation(() =>
						this.storeUnlocked(key, metadata, size, (filePath) => rename(stagedPath, filePath)),
					)
				} finally {
					// Gone after a successful rename; removes the staged bytes otherwise.
					await unlink(stagedPath).catch(() => {})
				}
			},
			abort: async () => {
				if (await settle()) await unlink(stagedPath).catch(() => {})
			},
		}
	}

	async delete(key: string): Promise<void> {
		await this.withMutation(() => this.deleteUnlocked(key))
	}

	private async deleteUnlocked(key: string): Promise<void> {
		const filePath = this.getFilePath(key)
		const metaPath = this.getMetaPath(key)

		const entry = this.metadataIndex.get(key)
		if (entry) {
			this.currentSize -= entry.size
			this.metadataIndex.delete(key)
		}

		await Promise.all([unlink(filePath).catch(() => {}), unlink(metaPath).catch(() => {})])

		// Clean up empty parent directories.
		await this.cleanupEmptyDirectories(dirname(filePath))
	}

	async exists(key: string): Promise<boolean> {
		await this.initialization
		const filePath = this.getFilePath(key)
		try {
			const fileStat = await stat(filePath)
			return fileStat.isFile()
		} catch (error) {
			const code = getErrnoCode(error)
			if (code === 'ENOENT' || code === 'ENOTDIR') {
				return false
			}
			throw error
		}
	}

	async *listKeys(prefix?: string): AsyncIterableIterator<string> {
		await this.initialization
		if (!existsSync(this.config.directory)) {
			return
		}

		const searchDirectory = prefix?.endsWith('/') ? this.getFilePath(prefix) : this.config.directory
		if (!existsSync(searchDirectory)) {
			return
		}

		for await (const key of this.listKeysRecursive(searchDirectory, prefix)) {
			yield key
		}
	}

	/**
	 * Recursively list keys from a directory and its subdirectories.
	 */
	private async *listKeysRecursive(dir: string, prefix?: string): AsyncIterableIterator<string> {
		const entries = await readdir(dir, { withFileTypes: true })

		for (const entry of entries) {
			const fullPath = join(dir, entry.name)

			if (entry.isDirectory()) {
				if (INTERNAL_DIRECTORIES.has(entry.name)) continue
				// Recurse into subdirectory
				for await (const key of this.listKeysRecursive(fullPath, prefix)) {
					yield key
				}
			} else if (!entry.name.endsWith('.meta')) {
				// Data file - read metadata to get original key
				const metaPath = `${fullPath}.meta`
				try {
					const metaContent = await readFile(metaPath, 'utf-8')
					const metadata = JSON.parse(metaContent) as StorageMetadata
					const originalKey = metadata.key

					if (!prefix || originalKey.startsWith(prefix)) {
						yield originalKey
					}
				} catch {}
			}
		}
	}

	async deleteMany(keys: string[]): Promise<void> {
		await this.withMutation(async () => {
			for (const key of keys) {
				await this.deleteUnlocked(key)
			}
		})
	}

	async deletePrefix(prefix: string): Promise<number> {
		return await this.withMutation(() => this.deletePrefixUnlocked(prefix))
	}

	private async deletePrefixUnlocked(prefix: string): Promise<number> {
		if (!prefix.endsWith('/')) {
			const keys: string[] = []
			for await (const key of this.listKeys(prefix)) {
				keys.push(key)
			}
			for (const key of keys) {
				await this.deleteUnlocked(key)
			}
			return keys.length
		}

		const prefixDirectory = this.getFilePath(prefix)
		if (!existsSync(prefixDirectory)) return 0

		const invalidationDirectory = join(resolve(this.config.directory), INVALIDATED_DIRECTORY)
		await mkdir(invalidationDirectory, { recursive: true })
		const detachedDirectory = join(
			invalidationDirectory,
			`${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`,
		)

		try {
			await rename(prefixDirectory, detachedDirectory)
		} catch (error) {
			if (getErrnoCode(error) === 'ENOENT') return 0
			throw error
		}

		let deleted = 0
		for (const [key, entry] of this.metadataIndex) {
			if (!key.startsWith(prefix)) continue
			this.metadataIndex.delete(key)
			this.currentSize -= entry.size
			deleted++
		}

		void rm(detachedDirectory, { recursive: true, force: true }).catch(() => {})
		return deleted
	}

	async getMetadata(key: string): Promise<StorageMetadata | null> {
		await this.initialization
		const metaPath = this.getMetaPath(key)

		try {
			const content = await readFile(metaPath, 'utf-8')
			if (!content.trim()) {
				return null
			}
			const metadata = JSON.parse(content) as StorageMetadata

			// Convert date strings back to Date objects
			metadata.createdAt = new Date(metadata.createdAt)
			metadata.lastAccessed = new Date(metadata.lastAccessed)
			if (metadata.ttl) {
				metadata.ttl = new Date(metadata.ttl)
			}

			return metadata
		} catch (error) {
			const code = getErrnoCode(error)
			if (code === 'ENOENT' || code === 'ENOTDIR' || code === 'EISDIR') {
				return null
			}
			if (error instanceof SyntaxError) {
				return null
			}
			throw error
		}
	}

	/** Refresh the in-memory recency that LRU eviction sorts by. */
	recordAccess(key: string, accessedAt: Date): void {
		const entry = this.metadataIndex.get(key)
		if (entry && accessedAt > entry.lastAccessed) entry.lastAccessed = accessedAt
	}

	async setMetadata(key: string, metadata: StorageMetadata): Promise<void> {
		await this.withMutation(() => this.setMetadataUnlocked(key, metadata))
	}

	async setMetadataIfChecksumMatches(
		key: string,
		expectedChecksum: string,
		metadata: StorageMetadata,
	): Promise<boolean> {
		return await this.withMutation(async () => {
			const current = await this.getMetadata(key)
			if (!current || current.checksum !== expectedChecksum) return false
			await this.setMetadataUnlocked(key, metadata)
			return true
		})
	}

	private async setMetadataUnlocked(key: string, metadata: StorageMetadata): Promise<void> {
		// Match other tiers: metadata updates are a no-op for absent data. This also
		// prevents a skipped oversized stream write from leaving an orphan .meta file.
		const entry = this.metadataIndex.get(key)
		if (!entry) return

		const metaPath = this.getMetaPath(key)
		if (!(await this.writeMetadataAtomically(metaPath, metadata))) return

		// Keep the in-memory index in sync so eviction sees updated access data. A
		// batched stats write may carry an older time than a read recorded since.
		if (metadata.lastAccessed > entry.lastAccessed) entry.lastAccessed = metadata.lastAccessed
		if (metadata.ttl) {
			entry.ttl = metadata.ttl
		} else {
			delete entry.ttl
		}
	}

	/**
	 * Bytes the tier currently holds, from its in-memory index.
	 *
	 * @remarks
	 * Constant time and lock-free, unlike {@link getStats}, which walks the
	 * directory under the mutation lock. Writes still in flight are not counted.
	 */
	getIndexedBytes(): number {
		return this.currentSize
	}

	async getStats(): Promise<TierStats> {
		return await this.withMutation(async () => {
			if (!existsSync(this.config.directory)) {
				return { bytes: 0, items: 0 }
			}

			return await this.getStatsRecursive(this.config.directory)
		})
	}

	/**
	 * Recursively collect stats from a directory and its subdirectories.
	 */
	private async getStatsRecursive(dir: string): Promise<TierStats> {
		let bytes = 0
		let items = 0

		const entries = await readdir(dir, { withFileTypes: true })

		for (const entry of entries) {
			const fullPath = join(dir, entry.name)

			if (entry.isDirectory()) {
				if (INTERNAL_DIRECTORIES.has(entry.name)) continue
				const subStats = await this.getStatsRecursive(fullPath)
				bytes += subStats.bytes
				items += subStats.items
			} else if (!entry.name.endsWith('.meta')) {
				const fileStats = await stat(fullPath)
				bytes += fileStats.size
				items++
			}
		}

		return { bytes, items }
	}

	/**
	 * Sweep and delete all entries whose TTL has expired.
	 *
	 * @returns Number of expired entries deleted
	 */
	async gc(): Promise<number> {
		return await this.withMutation(async () => {
			const now = Date.now()
			const expired: string[] = []

			for (const [key, entry] of this.metadataIndex) {
				if (entry.ttl && now > entry.ttl.getTime()) {
					expired.push(key)
				}
			}

			for (const key of expired) {
				await this.deleteUnlocked(key)
			}

			return expired.length
		})
	}

	/**
	 * Stop the automatic GC interval. Call this before discarding the tier.
	 */
	dispose(): void {
		if (this.gcTimer) {
			clearInterval(this.gcTimer)
			this.gcTimer = null
		}
	}

	async clear(): Promise<void> {
		await this.withMutation(async () => {
			await rm(this.config.directory, { recursive: true, force: true })
			await this.ensureDirectory()
			this.metadataIndex.clear()
			this.currentSize = 0
		})
	}

	/**
	 * Clean up empty parent directories after file deletion.
	 *
	 * @param dirPath - Directory path to start cleanup from
	 *
	 * @remarks
	 * Recursively removes empty directories up to (but not including) the base directory.
	 * This prevents directory bloat when files with nested paths are deleted.
	 *
	 * rmdir refuses a directory that still has entries, so this never lists one. Every
	 * delete and eviction ends here inside the mutation queue, and a flat directory such
	 * as `cas/` can hold hundreds of thousands of files.
	 */
	private async cleanupEmptyDirectories(dirPath: string): Promise<void> {
		// Don't remove the base directory
		if (dirPath === this.config.directory || !dirPath.startsWith(this.config.directory)) {
			return
		}

		try {
			await rmdir(dirPath)
		} catch {
			// Not empty, already gone, or not removable: leave it and its parents.
			return
		}
		await this.cleanupEmptyDirectories(dirname(dirPath))
	}

	/**
	 * Atomically write metadata to avoid readers seeing partial JSON.
	 */
	private async writeMetadataAtomically(metaPath: string, metadata: StorageMetadata): Promise<boolean> {
		const tempMetaPath = `${metaPath}.tmp-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`
		try {
			await writeFile(tempMetaPath, JSON.stringify(metadata, null, 2))
			await rename(tempMetaPath, metaPath)
			return true
		} catch (error) {
			await unlink(tempMetaPath).catch(() => {})
			// An external invalidation may remove the directory between path creation
			// and this write. Do not recreate it and accidentally resurrect stale data.
			const code = getErrnoCode(error)
			if (code === 'ENOENT' || code === 'EINVAL') return false
			throw error
		}
	}

	/**
	 * Get the filesystem path for a key's data file.
	 */
	private getFilePath(key: string): string {
		const encoded = encodeKey(key, this.encodeColons)
		// Reject traversal segments. The cache-root containment check below only
		// prevents escape outside the configured directory; a key such as
		// `a/site/../../b/site/x` still resolves under the root but relocates the
		// object to another tenant's prefix, and directory-aligned deletePrefix/
		// listKeys would then miss it during invalidation. Refuse `.`/`..`
		// segments outright so logical keys map 1:1 to their physical prefix.
		for (const segment of encoded.split('/')) {
			if (segment === '..' || segment === '.') {
				throw new Error(`Storage key contains a traversal segment: ${key}`)
			}
		}
		const baseDir = resolve(this.config.directory)
		const filePath = resolve(baseDir, encoded)
		const relativePath = relative(baseDir, filePath)

		if (relativePath === '' || relativePath === '..' || relativePath.startsWith(`..${sep}`)) {
			throw new Error(`Storage key resolves outside configured directory: ${key}`)
		}

		return filePath
	}

	/**
	 * Get the filesystem path for a key's metadata file.
	 */
	private getMetaPath(key: string): string {
		return `${this.getFilePath(key)}.meta`
	}

	private exceedsSizeLimit(size: number): boolean {
		return this.config.maxSizeBytes !== undefined && size > this.config.maxSizeBytes
	}

	private async discardStream(stream: NodeJS.ReadableStream): Promise<void> {
		for await (const _chunk of stream) {
			// Consume skipped cache data so other tee destinations are not backpressured.
		}
	}

	private async ensureDirectory(): Promise<void> {
		await mkdir(this.config.directory, { recursive: true })
	}

	private async evictIfNeeded(incomingSize: number): Promise<void> {
		if (!this.config.maxSizeBytes) {
			return
		}

		if (this.currentSize + incomingSize <= this.config.maxSizeBytes) {
			return
		}

		const entries = Array.from(this.metadataIndex.entries()).map(([key, info]) => ({
			key,
			...info,
		}))

		const policy = this.config.evictionPolicy ?? 'lru'
		entries.sort((a, b) => {
			switch (policy) {
				case 'lru':
					return a.lastAccessed.getTime() - b.lastAccessed.getTime()
				case 'fifo':
					return a.createdAt.getTime() - b.createdAt.getTime()
				case 'size':
					return b.size - a.size
				default:
					return 0
			}
		})

		for (const entry of entries) {
			if (this.currentSize + incomingSize <= this.config.maxSizeBytes) {
				break
			}

			await this.deleteUnlocked(entry.key)
		}
	}
}
