/** moderation.wisp.place, as in services-rs/wisp-runtime/src/takedowns.rs. */
const DEFAULT_LABELER_DID = 'did:plc:25fzqofm2xkx27bcaicxbyxk'

/** The labeler to obey: `WISP_LABELER_DID`, or moderation.wisp.place; null when takedowns are off. */
export function resolveLabelerDid(env: Readonly<Record<string, string | undefined>>): string | null {
	const value = env.WISP_LABELER_DID?.trim()
	return value === 'off' ? null : value || DEFAULT_LABELER_DID
}

/** Any client whose tagged template runs a query: postgres or Bun's SQL. */
type Sql = (strings: TemplateStringsArray, ...values: unknown[]) => PromiseLike<unknown>

/**
 * Accounts whose PDS must not be asked for anything: taken down, by the same rule as the Rust
 * services (`ACTIVE_TAKEDOWNS`), or on hold, which the result does not tell apart. Throws when that
 * cannot be read; only an installation without the labeler's tables has nothing to obey.
 */
export async function takenDownAccounts(sql: Sql, labeler: string | null): Promise<string[]> {
	if (labeler === null) return []
	const [tables] = (await sql`
		SELECT to_regclass('labeler_labels') IS NOT NULL AS labels, to_regclass('moderation_holds') IS NOT NULL AS holds
	`) as { labels: boolean; holds: boolean }[]
	if (!tables?.labels) return []
	const labels = (await sql`
		SELECT uri FROM (
			SELECT DISTINCT ON (uri) uri, neg, exp FROM labeler_labels
			WHERE val = '!takedown' AND src = ${labeler}
			ORDER BY uri, seq DESC
		) latest
		WHERE NOT neg AND (exp IS NULL OR exp::timestamptz > now()) AND uri LIKE 'did:%'
	`) as { uri: string }[]
	const holds = tables.holds
		? ((await sql`
				SELECT subject AS uri FROM moderation_holds WHERE released_at IS NULL AND subject LIKE 'did:%'
			`) as { uri: string }[])
		: []
	return [...new Set([...labels, ...holds].map((row) => row.uri))]
}
