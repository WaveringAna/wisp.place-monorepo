import { QueryClient, type QueryKey, useMutation, useQueryClient } from '@tanstack/react-query'
import { SessionExpiredError } from '../accounts/types'
import { errorStatus, errorText } from '../api/errors'
import { notify } from '../store'

/** A failure worth trying again: the network, or a server having a bad moment. Not a refusal. */
const isTransient = (error: unknown): boolean => {
	if (error instanceof SessionExpiredError) return false
	const status = errorStatus(error)
	return status === null || status >= 500
}

export const createQueryClient = () =>
	new QueryClient({
		defaultOptions: {
			queries: {
				staleTime: 30_000,
				retry: (failures, error) => failures < 2 && isTransient(error),
			},
		},
	})

/** Everything cached is filed under the account it belongs to, so one account's data never answers for another. */
export const keys = {
	account: (did: string) => ['account', did] as const,
	status: (did: string) => ['account', did, 'status'] as const,
	sites: (did: string) => ['account', did, 'sites'] as const,
	pdsSync: (did: string) => ['account', did, 'pds-sync'] as const,
	domains: (did: string) => ['account', did, 'domains'] as const,
	transfers: (did: string) => ['account', did, 'transfers'] as const,
	siteSettings: (did: string, rkey: string) => ['account', did, 'site-settings', rkey] as const,
	shares: (did: string, siteId: string) => ['account', did, 'shares', siteId] as const,
	marque: (did: string, domain: string) => ['account', did, 'marque', domain] as const,
	webhooks: (did: string) => ['account', did, 'webhooks'] as const,
	deliveries: (did: string) => ['account', did, 'webhook-deliveries'] as const,
	secrets: (did: string) => ['account', did, 'secrets'] as const,
	previews: (did: string) => ['account', did, 'previews'] as const,
	wispAvailability: (label: string) => ['wisp-availability', label] as const,
}

/**
 * When the dashboard last changed what a list shows. Lists are normally read from a nearby replica,
 * which can lag that change, so for a while afterwards the list asks for the primary instead.
 */
const changedAt = new Map<string, number>()
const FRESH_READ_MS = 60_000

export const markChanged = (key: QueryKey) => changedAt.set(JSON.stringify(key), Date.now())

export const changedRecently = (key: QueryKey) =>
	Date.now() - (changedAt.get(JSON.stringify(key)) ?? Number.NEGATIVE_INFINITY) < FRESH_READ_MS

interface ActionOptions<V, R> {
	/** The lists to refetch once the action has gone through. */
	invalidates?: (variables: V, result: R) => readonly QueryKey[]
	success?: string | ((result: R, variables: V) => string)
	/** Prefix for the status line when the action fails. */
	failure: string
}

/** A mutation that refreshes what it touched and reports to the status line either way. */
export function useAction<V, R>(run: (variables: V) => Promise<R>, options: ActionOptions<V, R>) {
	const client = useQueryClient()
	return useMutation({
		mutationFn: run,
		onSuccess: async (result, variables) => {
			const touched = options.invalidates?.(variables, result) ?? []
			for (const queryKey of touched) markChanged(queryKey)
			await Promise.all(touched.map((queryKey) => client.invalidateQueries({ queryKey })))
			const { success } = options
			if (success) notify.ok(typeof success === 'function' ? success(result, variables) : success)
		},
		onError: (error) => notify.error(`${options.failure}: ${errorText(error)}`),
	})
}
