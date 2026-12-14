/** SQLSTATE foreign_key_violation, as Bun's SQL client reports it. */
export const isForeignKeyViolation = (err: unknown): boolean => (err as { errno?: unknown } | null)?.errno === '23503'
