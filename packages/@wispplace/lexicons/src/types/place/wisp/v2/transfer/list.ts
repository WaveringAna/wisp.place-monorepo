/**
 * GENERATED CODE - DO NOT MODIFY
 */
import { type ValidationResult, BlobRef } from '@atproto/lexicon'
import { CID } from 'multiformats/cid'
import { validate as _validate } from '../../../../../lexicons.js'
import {
  type $Typed,
  is$typed as _is$typed,
  type OmitKey,
} from '../../../../../util.js'
import type * as PlaceWispV2TransferDefs from './defs.js'

const is$typed = _is$typed,
  validate = _validate
const id = 'place.wisp.v2.transfer.list'

export type QueryParams = {}
export type InputSchema = undefined

export interface OutputSchema {
  incoming: PlaceWispV2TransferDefs.OfferView[]
  outgoing: PlaceWispV2TransferDefs.OfferView[]
}

export type HandlerInput = void

export interface HandlerSuccess {
  encoding: 'application/json'
  body: OutputSchema
  headers?: { [key: string]: string }
}

export interface HandlerError {
  status: number
  message?: string
  error?: 'AuthenticationRequired'
}

export type HandlerOutput = HandlerError | HandlerSuccess
