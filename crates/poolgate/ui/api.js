// Admin API client. The token lives in sessionStorage only and is never logged.

import { t } from './i18n.js';

const TOKEN_KEY = 'poolgate.admin_token';

export class ApiError extends Error {
  constructor(status, code, message, field = null, reason = null, signedInAs = null, detail = null) {
    super(message);
    this.status = status;
    this.code = code;
    this.field = field;
    this.reason = reason;
    // On account_mismatch: the known account the browser was signed in to, `{id, name}`.
    this.signedInAs = signedInAs;
    // On sign_in_refused: what the provider said, on one plain line.
    this.detail = detail;
    // Seconds to wait before asking again, from a Retry-After header in seconds; null without one.
    this.retryAfter = null;
  }
}

// The ApiError an error body describes, for errors that arrive inside a 200 answer
// (a sign-in that failed while the console was polling it).
export function errorFromBody(body, status = 0) {
  return new ApiError(status, body?.code ?? 'unknown', body?.message || t('common.http', { status }), body?.field ?? null, body?.reason ?? null, body?.signed_in_as ?? null, body?.detail ?? null);
}

let onUnauthorized = () => {};
// Used when sessionStorage is unavailable.
let memoryToken = null;

export const token = {
  get: () => {
    try {
      return sessionStorage.getItem(TOKEN_KEY);
    } catch {
      return null;
    }
  },
  set: (v) => {
    try {
      sessionStorage.setItem(TOKEN_KEY, v);
    } catch {
      // Without storage the token lasts until the page reloads.
    }
    memoryToken = v;
  },
  clear: () => {
    try {
      sessionStorage.removeItem(TOKEN_KEY);
    } catch {
      // Nothing stored.
    }
    memoryToken = null;
  },
};

export function setUnauthorizedHandler(fn) {
  onUnauthorized = fn;
}

// A lockout: the server refuses this address for a while after too many wrong tokens. Until it
// ends no request is sent; each call fails at once with a copy of the lockout's error.
let onLockout = () => {};
let lockout = null;

export function setLockoutHandler(fn) {
  onLockout = fn;
}

function isLockoutAnswer(err) {
  return err.status === 429 && err.code === 'rate_limited';
}

function heldByLockout() {
  if (!lockout) return null;
  const left = Math.ceil((lockout.until - Date.now()) / 1000);
  if (left <= 0) {
    lockout = null;
    return null;
  }
  const err = new ApiError(429, 'rate_limited', lockout.message);
  err.retryAfter = left;
  return err;
}

// Retry-After in seconds. The HTTP-date form is not used by poolgate and reads as unknown.
function retryAfterSecs(res) {
  const v = (res.headers.get('Retry-After') || '').trim();
  return /^\d+$/.test(v) ? Number(v) : null;
}

// Sends one admin request and resolves with the Response; rejects with ApiError when the
// server cannot be reached.
async function send(method, path, body, opts) {
  const held = heldByLockout();
  if (held) throw held;
  const tok = opts.token ?? token.get() ?? memoryToken;
  const headers = { Accept: opts.accept ?? 'application/json' };
  if (tok) headers.Authorization = `Bearer ${tok}`;
  if (body !== undefined) headers['Content-Type'] = 'application/json';
  try {
    return await fetch(path, {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
      cache: 'no-store',
      credentials: 'omit',
    });
  } catch {
    throw new ApiError(0, 'network', t('common.networkError'));
  }
}

// The ApiError for an answer that is not a success. A 401 forgets the token and calls the
// unauthorized handler.
async function failure(res, opts) {
  let data = null;
  try {
    const text = await res.text();
    data = text ? JSON.parse(text) : null;
  } catch {
    data = null;
  }
  const err = data && data.error ? data.error : null;
  const apiErr = new ApiError(
    res.status,
    err?.code ?? 'http_' + res.status,
    err?.message || t('common.http', { status: res.status }),
    err?.field ?? null,
    err?.reason ?? null,
    err?.signed_in_as ?? null,
    err?.detail ?? null,
  );
  apiErr.retryAfter = retryAfterSecs(res);
  if (isLockoutAnswer(apiErr)) {
    const until = Date.now() + (apiErr.retryAfter ?? 60) * 1000;
    if (!lockout || until > lockout.until) lockout = { until, message: apiErr.message };
    onLockout(apiErr);
  }
  if (res.status === 401 && !opts.token) {
    token.clear();
    onUnauthorized();
  }
  return apiErr;
}

async function json(res) {
  const text = await res.text();
  if (!text) return null;
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

// Sends one admin request. Resolves with the parsed JSON (or null for 204), rejects with ApiError.
export async function api(method, path, body, opts = {}) {
  const res = await send(method, path, body, opts);
  if (res.status === 204) return null;
  if (!res.ok) throw await failure(res, opts);
  return json(res);
}

// The target of a `Link: <...>; rel="next"` header, kept only when it is a ledger page of this
// server.
function nextLink(res) {
  const header = res.headers.get('Link') || '';
  for (const part of header.split(',')) {
    const m = /^\s*<([^>]*)>\s*;(.*)$/.exec(part);
    if (m && /(^|;)\s*rel="?next"?\s*(;|$)/.test(m[2]) && m[1].startsWith('/api/requests?')) return m[1];
  }
  return null;
}

// One page of the ledger: its rows, most recent first, and the address of the next (older)
// page, or null when nothing older remains.
export async function getPage(path) {
  const res = await send('GET', path, undefined, {});
  if (!res.ok) throw await failure(res, {});
  const rows = await json(res);
  return { rows: Array.isArray(rows) ? rows : [], next: nextLink(res) };
}

// The file name a Content-Disposition header gives, when it is a plain one.
function fileName(res) {
  const m = /filename="([^"\\/]+)"/.exec(res.headers.get('Content-Disposition') || '');
  return m ? m[1] : null;
}

// Fetches a file from the admin API with the token. Resolves with `{ blob, name }`; rejects with
// ApiError, `code` 'cut_short' when the answer started but did not arrive in full.
export async function download(path, accept) {
  const res = await send('GET', path, undefined, { accept });
  if (!res.ok) throw await failure(res, {});
  let blob;
  try {
    blob = await res.blob();
  } catch {
    throw new ApiError(res.status, 'cut_short', t('common.networkError'));
  }
  return { blob, name: fileName(res) };
}

export const get = (path, opts) => api('GET', path, undefined, opts);
export const post = (path, body) => api('POST', path, body ?? {});
export const patch = (path, body) => api('PATCH', path, body);
export const del = (path) => api('DELETE', path);
