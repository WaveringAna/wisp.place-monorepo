import type {} from '@atcute/lexicons';
import * as v from '@atcute/lexicons/validations';
import type {} from '@atcute/lexicons/ambient';

const _mainSchema = /*#__PURE__*/ v.procedure(
	"place.wisp.v2.site.sync",
	{
		"params": null,
		"input": null,
		"output": {
			"type": "lex",
			"schema": /*#__PURE__*/ v.object(
				{
					/**
					 * place.wisp.fs records found on the caller's PDS.
					 * @minimum 0
					 */
					"found": /*#__PURE__*/ v.integer(),
					/**
					 * Sites handed to the host to fetch.
					 * @minimum 0
					 */
					"queued": /*#__PURE__*/ v.integer(),
				}
			),
		}
	}
);
type main$schematype = typeof _mainSchema;

export interface mainSchema extends main$schematype {}
export const mainSchema = _mainSchema as mainSchema;

export interface $params {}

export interface $output extends v.InferXRPCBodyInput<mainSchema['output']> {}
declare module '@atcute/lexicons/ambient' {
	interface XRPCProcedures {
		"place.wisp.v2.site.sync": mainSchema;
	}
}
