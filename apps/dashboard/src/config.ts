import type { DashboardConfig } from '@wispplace/constants/dashboard-config'

export type { DashboardConfig }

const CONFIG_ELEMENT = 'wisp-config'

/** Reads the config main-app wrote into the page. Throws when the page was served without one. */
export function readConfig(doc: Document = document): DashboardConfig {
	const text = doc.getElementById(CONFIG_ELEMENT)?.textContent?.trim()
	if (!text || text.startsWith('{{')) throw new Error('the dashboard was served without its configuration')
	return JSON.parse(text) as DashboardConfig
}
