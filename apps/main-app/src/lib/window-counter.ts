/** Fixed-window counters, per instance; enough to stop one client writing rows without end. */
export class WindowCounter {
	readonly #windows = new Map<string, { start: number; count: number }>()
	constructor(
		readonly limit: number,
		readonly windowSeconds: number,
		readonly maxKeys = 50_000,
	) {}

	#window(key: string, now: number) {
		const current = this.#windows.get(key)
		return current && now - current.start < this.windowSeconds ? current : { start: now, count: 0 }
	}

	/** When the window `key` is counted in began. */
	windowStart(key: string, now: number): number {
		return this.#window(key, now).start
	}

	/** Whether `key` has room left in this window. */
	allows(key: string, now: number): boolean {
		return this.#window(key, now).count < this.limit
	}

	/** Counts one for `key`. */
	take(key: string, now: number): void {
		const window = this.#window(key, now)
		window.count++
		this.#windows.delete(key)
		if (this.#windows.size >= this.maxKeys) {
			const oldest = this.#windows.keys().next()
			if (!oldest.done) this.#windows.delete(oldest.value)
		}
		this.#windows.set(key, window)
	}
}
