/**
 * GENERATED CODE - DO NOT MODIFY
 */
import { type ValidationResult, BlobRef } from '@atproto/lexicon'
import { CID } from 'multiformats/cid'
import { validate as _validate } from '../../../../../lexicons'
import {
  type $Typed,
  is$typed as _is$typed,
  type OmitKey,
} from '../../../../../util'
import type * as PlaceWispV2SiteGetList from './getList'

const is$typed = _is$typed,
  validate = _validate
const id = 'place.wisp.v2.site.setAddress'

export type QueryParams = {}

export interface InputSchema {
  /** The caller's place.wisp.fs record key. The site does not have to be cached yet. */
  siteRkey: string
  /** A wisp subdomain the caller holds, such as bunny.wisp.place. Omit to follow the account's default subdomain. */
  domain?: string
}

export interface OutputSchema {
  siteRkey: string
  address?: PlaceWispV2SiteGetList.SiteAddress
}

export interface HandlerInput {
  encoding: 'application/json'
  body: InputSchema
}

export interface HandlerSuccess {
  encoding: 'application/json'
  body: OutputSchema
  headers?: { [key: string]: string }
}

export interface HandlerError {
  status: number
  message?: string
  error?:
    'AuthenticationRequired' | 'InvalidRequest' | 'InvalidDomain' | 'NotFound'
}

export type HandlerOutput = HandlerError | HandlerSuccess
