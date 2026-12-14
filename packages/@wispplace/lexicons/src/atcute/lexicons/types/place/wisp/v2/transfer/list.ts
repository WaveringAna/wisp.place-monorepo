import type {} from '@atcute/lexicons';
import * as v from '@atcute/lexicons/validations';
import type {} from '@atcute/lexicons/ambient';
import * as PlaceWispV2TransferDefs from "./defs.js";

const _mainSchema = /*#__PURE__*/ v.query(
	"place.wisp.v2.transfer.list",
	{
		"params": null,
		"output": {
			"type": "lex",
			"schema": /*#__PURE__*/ v.object(
				{
					get "incoming"() {
						return /*#__PURE__*/ v.array(PlaceWispV2TransferDefs.offerViewSchema)
					},
					get "outgoing"() {
						return /*#__PURE__*/ v.array(PlaceWispV2TransferDefs.offerViewSchema)
					},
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
	interface XRPCQueries {
		"place.wisp.v2.transfer.list": mainSchema;
	}
}
