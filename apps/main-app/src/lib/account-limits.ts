import {
	MAX_FILE_COUNT,
	MAX_FILE_SIZE,
	MAX_PRIVATE_SITE_FILE_COUNT,
	MAX_PRIVATE_SITE_SIZE,
	MAX_SITE_SIZE,
	MAX_SITE_SIZE_SUPPORTER,
} from '@wispplace/constants'

/** Wisp subdomains an account without a supporter badge may hold. Supporters have no limit. */
export const FREE_WISP_SUBDOMAIN_LIMIT = 3

export interface AccountLimits {
	siteBytes: number
	fileBytes: number
	fileCount: number
	privateSiteBytes: number
	privateSiteFileCount: number
	/** Absent for supporters, who may hold any number. */
	wispSubdomains?: number
}

/** The limits an account works under, as account.getStatus reports them. */
export const accountLimits = (supporter: boolean): AccountLimits => ({
	siteBytes: supporter ? MAX_SITE_SIZE_SUPPORTER : MAX_SITE_SIZE,
	fileBytes: MAX_FILE_SIZE,
	fileCount: MAX_FILE_COUNT,
	privateSiteBytes: MAX_PRIVATE_SITE_SIZE,
	privateSiteFileCount: MAX_PRIVATE_SITE_FILE_COUNT,
	...(supporter ? {} : { wispSubdomains: FREE_WISP_SUBDOMAIN_LIMIT }),
})
