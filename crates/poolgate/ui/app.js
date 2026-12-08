// poolgate admin console: shell, screens, dialogs and the refresh loop.

import { t, tn, fmt, has, locale, language, languages, setLanguage } from './i18n.js';
import { h, s, morph, copyText } from './dom.js';
import { get, post, patch, del, getPage, download, token, setUnauthorizedHandler, setLockoutHandler, ApiError, errorFromBody } from './api.js';
import { stackedColumns, columnsTooltip, meter, meterAbsent, peekSlot } from './charts.js';

const REFRESH_MS = 5000;
const POOL_NAME = /^[a-z0-9_-]{1,32}$/;
const WINDOWS = ['1h', '5h', '24h', '7d', '30d'];
const GROUPS = ['key', 'owner', 'account', 'model', 'pool', 'provider'];
// Filter of the latest requests: every request, one wire family, or the paid ones.
const REQUEST_FILTERS = ['all', 'anthropic', 'codex', 'paid'];
// Rows fetched for the latest requests, so that a filter still has rows to show.
const REQUESTS_FETCHED = 60;
const REQUESTS_SHOWN = 12;
// Rows of one page of the requests ledger.
const LEDGER_PAGE = 100;
const EXPORT_FORMATS = ['csv', 'json'];
// Lengths offered for opening key requests, in minutes (the server takes 1 to 60).
const WINDOW_MINUTES = [5, 10, 15, 30, 60];
const METRICS = ['tokens', 'requests'];
const USABLE = new Set(['ready', 'near_limit']);

// `aliases` are French addresses that lead to the same screens, so saved links keep working.
const ROUTES = [
  { id: 'overview', hash: '#/', icon: 'grid' },
  { id: 'accounts', hash: '#/accounts', aliases: ['#/comptes'], icon: 'user' },
  { id: 'keys', hash: '#/keys', aliases: ['#/cles'], icon: 'key' },
  { id: 'usage', hash: '#/usage', icon: 'chart' },
  { id: 'ledger', hash: '#/requests', icon: 'list' },
  { id: 'pools', hash: '#/pools', icon: 'layers' },
  { id: 'settings', hash: '#/settings', aliases: ['#/reglages'], icon: 'sliders' },
];
const hashOf = (id) => ROUTES.find((r) => r.id === id).hash;

const state = {
  authed: false,
  booting: false,
  loginError: null,
  // Until when (ms) the server refuses this address after too many wrong tokens; no admin
  // call is sent before then.
  lockedUntil: 0,
  route: 'overview',
  data: {},
  loaded: new Set(),
  slow: false,
  offline: false,
  fetchError: null,
  ui: {
    ovMetric: 'tokens',
    ovRequests: 'all',
    usage: { window: '24h', group_by: 'key', metric: 'tokens', sort: 'total', dir: -1 },
    settingsDraft: null,
    settingsError: null,
    settingsBusy: false,
    rowErrors: {},
    probeBusy: false,
    probeResult: null,
    // Requests ledger. `before` (ms) shows the rows older than a chosen time instead of the
    // latest ones, `draft` is that time as typed and not yet applied. Once older pages are
    // loaded, `held` keeps every row shown so far, newest first, and `next` is the address of
    // the page after them; `gen` changes when the view starts over, so an answer for an earlier
    // view is dropped.
    ledger: { filter: 'all', before: null, draft: null, held: null, next: null, loading: false, error: null, gen: 0 },
    winMinutes: 10,
    // The `data-disclosure` names of the <details> the owner opened, so a redraw keeps them open.
    open: new Set(),
  },
  chartWidth: {},
};

const app = document.getElementById('app');
const tooltip = document.getElementById('tooltip');
const toasts = document.getElementById('toasts');
const nowSec = () => Math.floor(Date.now() / 1000);

// ---------------------------------------------------------------- icons

const ICONS = {
  grid: 'M4 4h6v6H4zM14 4h6v6h-6zM4 14h6v6H4zM14 14h6v6h-6z',
  user: 'M12 12a4 4 0 100-8 4 4 0 000 8zM4 20c0-3.3 3.6-6 8-6s8 2.7 8 6',
  key: 'M14.5 9.5a4.5 4.5 0 11-9 0 4.5 4.5 0 019 0zM13.2 12.6L20 19.4M17 16.4l2-2M15 14.4l1.6-1.6',
  chart: 'M4 20V10M10 20V4M16 20v-7M22 20H2',
  layers: 'M12 3l9 5-9 5-9-5 9-5zM3 13l9 5 9-5',
  sliders: 'M4 6h10M18 6h2M4 12h4M12 12h8M4 18h12M20 18h0M14 4v4M8 10v4M16 16v4',
  check: 'M5 12.5l4.5 4.5L19 7.5',
  alert: 'M12 4l9 16H3l9-16zM12 10v4.5M12 17.2v.3',
  pause: 'M12 21a9 9 0 100-18 9 9 0 000 18zM10 9v6M14 9v6',
  login: 'M14 4h4a2 2 0 012 2v12a2 2 0 01-2 2h-4M10 16l4-4-4-4M14 12H4',
  off: 'M12 21a9 9 0 100-18 9 9 0 000 18zM8 12h8',
  plus: 'M12 5v14M5 12h14',
  copy: 'M9 9h10v10H9zM5 15V5h10',
  sun: 'M12 16a4 4 0 100-8 4 4 0 000 8zM12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4',
  moon: 'M20 14.5A8 8 0 019.5 4 8 8 0 1020 14.5z',
  logout: 'M10 4H6a2 2 0 00-2 2v12a2 2 0 002 2h4M15 16l4-4-4-4M19 12H9',
  edit: 'M4 20h4L19 9l-4-4L4 16v4zM13.5 6.5l4 4',
  trash: 'M4 7h16M9 7V4h6v3M6 7l1 13h10l1-13',
  rotate: 'M20 11a8 8 0 10-2.3 5.7M20 4v7h-7',
  external: 'M14 4h6v6M20 4l-9 9M18 14v5a1 1 0 01-1 1H5a1 1 0 01-1-1V7a1 1 0 011-1h5',
  up: 'M12 19V5M6 11l6-6 6 6',
  down: 'M12 5v14M6 13l6 6 6-6',
  x: 'M6 6l12 12M18 6L6 18',
  arrow: 'M5 12h14M13 6l6 6-6 6',
  flask: 'M9 3h6M10 3v6L4.5 18.5A1.7 1.7 0 006 21h12a1.7 1.7 0 001.5-2.5L14 9V3M7 15h10',
  info: 'M12 21a9 9 0 100-18 9 9 0 000 18zM12 11v5M12 8v.2',
  globe: 'M12 21a9 9 0 100-18 9 9 0 000 18zM3.5 9h17M3.5 15h17M12 3c-2.4 2.5-3.6 5.5-3.6 9s1.2 6.5 3.6 9M12 3c2.4 2.5 3.6 5.5 3.6 9s-1.2 6.5-3.6 9',
  list: 'M9 6h11M9 12h11M9 18h11M4.5 6h.5M4.5 12h.5M4.5 18h.5',
  download: 'M12 4v11M7 10l5 5 5-5M5 20h14',
  gauge: 'M4.5 17.5a8.5 8.5 0 1115 0M12 15.5l3.5-5',
};

function icon(name, size = 16) {
  return s('svg', { class: 'icon', width: size, height: size, viewBox: '0 0 24 24', 'aria-hidden': 'true', focusable: 'false' }, s('path', { d: ICONS[name] }));
}

// ---------------------------------------------------------------- small components

const STATE_ICON = { ready: 'check', near_limit: 'alert', exhausted: 'pause', needs_login: 'login', disabled: 'off' };

// An account view without a `provider` field is an Anthropic subscription.
const providerOf = (a) => a.provider || 'anthropic';
const isApiKey = (a) => a.kind === 'api_key';
const vendorLabel = (v) => t(v === 'openrouter' ? 'vendor.openrouter' : 'vendor.custom');

// Who answers this account's readings and refusals.
function whoFor(a) {
  if (isApiKey(a)) return t(a.api?.vendor === 'openrouter' ? 'who.openrouter' : 'who.custom');
  return t(providerOf(a) === 'codex' ? 'who.codex' : 'who.anthropic');
}

// Whether the probe routes can read this account: every subscription, and the API-key
// accounts of a vendor with a spend reading.
const probeSupported = (a) => !isApiKey(a) || a.api?.vendor === 'openrouter';

function providerBadge(a) {
  const p = isApiKey(a) ? 'api' : providerOf(a);
  const known = has(`provider.${p}`);
  const title = p === 'api' ? t('provider.title.api', { vendor: vendorLabel(a.api?.vendor) }) : known ? t(`provider.title.${p}`) : null;
  return h('span', { class: ['badge', 'prov-badge', `prov-${p}`], title }, known ? t(`provider.${p}`) : p);
}

function stateLabel(acc) {
  return acc.state === 'needs_login' && isApiKey(acc) ? t('state.key_refused') : t(`state.${acc.state}`);
}

function stateBadge(acc, now, { compact = false } = {}) {
  const until = acc.state === 'exhausted' && acc.state_until ? t('state.until', { when: fmt.until(acc.state_until, now) }) : null;
  return h(
    'span',
    { class: ['badge', `st-${acc.state}`], title: until || null },
    icon(STATE_ICON[acc.state] || 'info', 14),
    h('span', stateLabel(acc)),
    until && !compact ? h('span', { class: 'badge-sub' }, `· ${until}`) : null,
  );
}

// The button that brings an account back from `needs_login`: a new sign-in for a
// subscription, a new key for an API-key account.
function reviveButton(a, attrs = {}) {
  return isApiKey(a)
    ? btn(t('acc.newKey'), { variant: 'primary', 'data-action': 'acc-edit', 'data-id': a.id, ...attrs }, 'key')
    : btn(t('acc.relogin'), { variant: 'primary', 'data-action': 'acc-relogin', 'data-id': a.id, ...attrs }, 'login');
}

function keyBadge(enabled) {
  return h('span', { class: ['badge', enabled ? 'st-ready' : 'st-disabled'] }, icon(enabled ? 'check' : 'off', 14), h('span', t(enabled ? 'key.state.enabled' : 'key.state.disabled')));
}

function chips(names, { ordered = false } = {}) {
  if (!names || !names.length) return h('span', { class: 'muted' }, t('common.empty'));
  return h(
    ordered ? 'ol' : 'ul',
    { class: ['chips', ordered && 'chips-ordered'] },
    names.map((n, i) =>
      h('li', { class: 'chip' }, ordered && names.length > 1 ? h('span', { class: 'chip-n', 'aria-hidden': 'true' }, String(i + 1)) : null, h('span', { class: 'chip-label' }, n)),
    ),
  );
}

function btn(label, attrs = {}, iconName = null) {
  const { variant = 'secondary', ...rest } = attrs;
  return h('button', { type: 'button', class: ['btn', `btn-${variant}`], ...rest }, iconName ? icon(iconName) : null, h('span', label));
}

function iconBtn(label, iconName, attrs = {}) {
  return h('button', { type: 'button', class: ['icon-btn', attrs.danger && 'icon-btn-danger'], 'aria-label': label, title: label, ...attrs, danger: null }, icon(iconName));
}

function toggleSwitch(on, label, attrs) {
  return h(
    'button',
    { type: 'button', role: 'switch', class: 'switch', 'aria-checked': on ? 'true' : 'false', 'aria-label': label, title: label, ...attrs },
    h('span', { class: 'switch-track', 'aria-hidden': 'true' }, h('span', { class: 'switch-thumb' })),
    h('span', { class: 'switch-text' }, t(on ? 'switch.on' : 'switch.off')),
  );
}

// The language menu: each language under its own name. A change goes through CHANGES.lang.
function languagePicker(id, extraClass = null) {
  const cur = language();
  return h(
    'div',
    { class: ['lang-pick', extraClass] },
    icon('globe'),
    h('label', { for: id, class: 'sr-only' }, t('app.language')),
    h(
      'select',
      { id, class: 'lang-select', 'data-change': 'lang', value: cur, title: t('app.language') },
      languages().map((l) => h('option', { value: l.code, lang: l.code, selected: l.code === cur }, l.name)),
    ),
  );
}

function pageHeader(title, subtitle, action) {
  return h('header', { class: 'page-head' }, h('div', h('h1', { id: 'page-title', tabindex: '-1' }, title), subtitle ? h('p', { class: 'page-sub' }, subtitle) : null), action ? h('div', { class: 'page-actions' }, action) : null);
}

function card(title, extra, ...body) {
  return h('section', { class: 'card' }, title ? h('div', { class: 'card-head' }, h('h2', title), extra || null) : null, ...body);
}

function emptyState(title, body, action) {
  return h('div', { class: 'empty' }, h('div', { class: 'empty-icon' }, icon('info', 20)), title ? h('h2', title) : null, h('p', body), action || null);
}

// Messages kept in `state` are stored as functions that word them, so a change of language
// rewords them at the next render.
const said = (m) => (typeof m === 'function' ? m() : m);

function rowError(id) {
  const msg = said(state.ui.rowErrors[id]);
  return msg ? h('p', { class: 'inline-error', role: 'alert' }, icon('alert', 14), h('span', msg)) : null;
}

function segmented(name, options, current, labelFor, legend) {
  return h(
    'fieldset',
    { class: 'segmented' },
    h('legend', { class: 'sr-only' }, legend),
    options.map((o) =>
      h(
        'label',
        { class: ['seg-opt', o === current && 'is-on'] },
        h('input', { type: 'radio', name, value: o, checked: o === current, 'data-change': name }),
        h('span', labelFor(o)),
      ),
    ),
  );
}

function tierLabel(tier) {
  if (!tier) return t('common.none');
  const m = /max_(\d+)x/i.exec(tier);
  if (m) return t('plan.max', { n: m[1] });
  const plan = ['pro', 'plus', 'team', 'enterprise', 'free'].find((p) => new RegExp(p, 'i').test(tier));
  return plan ? t(`plan.${plan}`) : tier;
}

// The line under an account's name: e-mail and plan for a subscription, vendor and host for
// an API key.
function accountSubline(a) {
  if (isApiKey(a)) {
    let host = '';
    try {
      host = a.api?.upstream_base ? new URL(a.api.upstream_base).host : '';
    } catch {
      host = a.api.upstream_base;
    }
    return host ? `${vendorLabel(a.api?.vendor)} · ${host}` : vendorLabel(a.api?.vendor);
  }
  return `${a.email || t('acc.email.none')} · ${tierLabel(a.tier)}`;
}

const usageTotal = (u) => (u ? u.input_tokens + u.output_tokens + u.cache_creation_input_tokens + u.cache_read_input_tokens : 0);
const rowTotal = (r) => r.input_tokens + r.output_tokens + r.cache_creation_input_tokens + r.cache_read_input_tokens;

function knownPools() {
  const set = new Set(['default']);
  for (const p of state.data.pools || state.data.overview?.pools || []) set.add(p.name);
  for (const a of state.data.accounts || state.data.overview?.accounts || []) a.pools.forEach((p) => set.add(p));
  for (const k of state.data.keys || []) k.route.forEach((p) => set.add(p));
  return [...set].sort((a, b) => (a === 'default' ? -1 : b === 'default' ? 1 : a.localeCompare(b, locale())));
}

const threshold = () => state.data.settings?.switch_threshold ?? 0.95;
const accountsList = () => state.data.accounts || state.data.overview?.accounts || [];

// Model-scoped weekly bucket of the Fable family, as named in the upstream headers.
const FABLE_BUCKET = '7d_oi';
const SIGNIN_WARN_SECS = 5 * 86400;

// Share of the input read from the prompt cache: read / (read + creation + input), null when
// nothing was sent.
function cacheRate(read, creation, input) {
  const den = (read ?? 0) + (creation ?? 0) + (input ?? 0);
  return den > 0 ? (read ?? 0) / den : null;
}

// The server's figure when it sends one, else the same ratio computed from the token counts.
function rowCacheRate(r) {
  if (r.cache_hit_rate !== undefined) return r.cache_hit_rate;
  return cacheRate(r.cache_read_input_tokens, r.cache_creation_input_tokens, r.input_tokens);
}

// none | hit | partial | miss, by the same rule as the server.
function requestCacheState(r) {
  if (r.cache_state) return r.cache_state;
  const u = r.usage;
  if (!u || (!u.cache_read_input_tokens && !u.cache_creation_input_tokens)) return 'none';
  const rate = cacheRate(u.cache_read_input_tokens, u.cache_creation_input_tokens, u.input_tokens);
  return rate >= 0.9 ? 'hit' : rate >= 0.5 ? 'partial' : 'miss';
}

function signinValidity(a, now) {
  if (isApiKey(a)) return null;
  const exp = a.refresh_expires_at;
  if (exp == null && providerOf(a) === 'codex') return h('span', { class: 'muted', title: t('acc.signin.notStatedTitle') }, t('acc.signin.notStated'));
  if (exp == null) return h('span', { class: 'muted' }, t('acc.signin.unknown'));
  const left = exp - now;
  return h(
    'div',
    { class: 'signin' },
    h(
      'span',
      { class: 'signin-date', title: a.token_expires_at ? t('acc.signin.token', { when: fmt.until(a.token_expires_at, now) }) : null },
      t(left <= 0 ? 'acc.signin.expiredOn' : 'acc.signin.until', { date: fmt.date(exp * 1000) }),
      a.refresh_expiry_assumed ? h('span', { class: 'signin-est', title: t('acc.signin.estimatedTitle') }, ` (${t('acc.signin.estimated')})`) : null,
    ),
    left <= 0
      ? h('span', { class: 'badge st-exhausted' }, icon('alert', 14), h('span', t('acc.signin.expired')))
      : left < SIGNIN_WARN_SECS
        ? h('span', { class: 'badge st-near_limit' }, icon('alert', 14), h('span', t('acc.signin.soon', { when: fmt.until(exp, now) })))
        : null,
  );
}

// Prefix of the named Codex families in `quota.extra`: `codex:<slug>`.
const CODEX_BUCKET = 'codex:';
const MODEL_DENIED_SECS = 86400;

const windowKnown = (w) => !!w && (w.utilization != null || w.resets_at != null);

// The 5-hour meter (or its absence on plans without that window), the weekly meter, the
// Fable weekly meter once the upstream has reported that bucket, and the named weekly
// families of a Codex plan. An API-key account shows its spend instead.
function accountMeters(a, now) {
  if (isApiKey(a)) return spendMeter(a, now);
  const q = a.quota || {};
  const thr = threshold();
  const fable = q.extra?.[FABLE_BUCKET];
  const named = Object.entries(q.extra || {})
    .filter(([k, w]) => k.startsWith(CODEX_BUCKET) && windowKnown(w))
    .sort(([x], [y]) => x.localeCompare(y, locale()));
  const fiveKnown = q.five_hour?.utilization != null;
  const weeklyKnown = q.seven_day?.utilization != null;
  let session;
  if (q.session_window === false) {
    session = meterAbsent({ label: t('meter.session'), text: t('meter.noSession'), title: t('meter.noSessionTitle'), foot: true });
  } else if (!fiveKnown && weeklyKnown && q.session_window !== true) {
    // A reading gave the weekly figures but nothing for the 5-hour window.
    session = meterAbsent({ label: t('meter.session'), text: t('meter.notReported'), title: t('meter.notReportedTitle'), foot: true });
  } else {
    session = meter({ label: t('meter.session'), utilization: q.five_hour?.utilization, resetsAt: q.five_hour?.resets_at ?? null, threshold: thr, now });
  }
  return [
    session,
    meter({ label: t('meter.weekly'), utilization: q.seven_day?.utilization, resetsAt: q.seven_day?.resets_at ?? null, threshold: thr, now }),
    windowKnown(fable) ? meter({ label: t('meter.fable'), utilization: fable.utilization, resetsAt: fable.resets_at ?? null, threshold: thr, now }) : null,
    ...named.map(([k, w]) => meter({ label: t('meter.named', { name: k.slice(CODEX_BUCKET.length) }), utilization: w.utilization, resetsAt: w.resets_at ?? null, threshold: thr, now })),
  ];
}

// Spend today against the daily cap, and when the provider's own counter was last read.
function spendMeter(a, now) {
  const sp = a.spend;
  const cap = sp?.cap_usd ?? a.api?.daily_cap_usd ?? null;
  const spent = sp?.today_usd ?? null;
  const label = t('meter.spend');
  const both = spent != null && cap != null;
  let foot;
  if (sp?.reading_at != null) {
    const reading = t('acc.spend.reading', { who: whoFor(a), when: fmt.ago(sp.reading_at, now) });
    foot = sp.limit_remaining_usd != null ? t('acc.spend.line', { reading, remaining: t('acc.spend.remaining', { amount: fmt.usd(sp.limit_remaining_usd) }) }) : reading;
  } else {
    foot = a.api?.vendor === 'openrouter' ? t('acc.spend.noReading') : ' ';
  }
  return h(
    'div',
    { class: 'spend-meter', title: t('acc.spend.title') },
    meter({
      label,
      utilization: both && cap > 0 ? spent / cap : null,
      threshold: 1,
      now,
      valueText: both ? t('meter.spendValue', { spent: fmt.usd(spent), cap: fmt.usd(cap) }) : null,
      ariaLabel: both ? t('meter.spendAria', { label, spent: fmt.usd(spent), cap: fmt.usd(cap) }) : null,
      foot,
    }),
  );
}

// Models the account's plan refused, from the view's entries still in force, or from the
// quota's own record on a view that lacks them.
function deniedNote(a, now) {
  const src = a.model_denied ?? Object.fromEntries(Object.entries(a.quota?.model_denied || {}).filter(([, at]) => now - at < MODEL_DENIED_SECS));
  const entries = Object.entries(src || {}).sort(([x], [y]) => x.localeCompare(y, locale()));
  if (!entries.length) return null;
  const list = entries.map(([model, at]) => t('acc.denied.item', { model, when: fmt.ago(at, now) })).join(', ');
  return h('p', { class: 'acc-denied small', title: t('acc.denied.title') }, icon('info', 14), h('span', t('acc.denied', { list })));
}

function refusalNote(a, now) {
  const r = a.refusal;
  if (!r) return null;
  return h(
    'p',
    { class: 'acc-refusal' },
    icon('alert', 14),
    h('span', t('acc.refusal', { who: whoFor(a), message: r.message || r.code }), ' ', h('span', { class: 'muted' }, `(${t('acc.refusal.title', { code: r.code, when: fmt.ago(r.at, now) })})`)),
  );
}

function probeNote(a, now) {
  const p = a.last_probe;
  if (!p) return null;
  const when = fmt.ago(p.at, now);
  const who = whoFor(a);
  if (p.outcome === 'ok') return h('p', { class: 'probe-note muted small' }, t(isApiKey(a) ? 'acc.probe.okSpend' : 'acc.probe.ok', { when }));
  const text =
    p.outcome === 'refused'
      ? p.http_status
        ? t('acc.probe.refused', { who, status: p.http_status, when })
        : t('acc.probe.refusedPlain', { who, when })
      : p.message
        ? t('acc.probe.failedMsg', { when, msg: p.message })
        : t('acc.probe.failed', { when });
  return h('p', { class: 'probe-note text-warn small', title: p.outcome === 'refused' ? p.message || null : null }, text);
}

// ---------------------------------------------------------------- toasts and tooltip

function toast(msg) {
  const el = h('div', { class: 'toast' }, icon('check', 14), h('span', msg));
  toasts.append(el);
  setTimeout(() => el.remove(), 4000);
}

function showTooltip(body, clientX, clientY) {
  tooltip.replaceChildren(body);
  tooltip.hidden = false;
  const r = tooltip.getBoundingClientRect();
  let x = clientX + 14;
  let y = clientY + 14;
  if (x + r.width > window.innerWidth - 8) x = clientX - r.width - 14;
  if (y + r.height > window.innerHeight - 8) y = clientY - r.height - 14;
  tooltip.style.left = `${Math.max(8, x)}px`;
  tooltip.style.top = `${Math.max(8, y)}px`;
}

function hideTooltip() {
  limitTip = null;
  tooltip.hidden = true;
  document.querySelectorAll('svg.chart .cursor').forEach((c) => c.setAttribute('visibility', 'hidden'));
}

function chartHover(svgEl, i, clientX, clientY) {
  const tip = columnsTooltip(svgEl, i);
  if (!tip) return hideTooltip();
  limitTip = null;
  svgEl.hoverIndex = i;
  const cursor = svgEl.querySelector('.cursor');
  if (cursor) {
    cursor.setAttribute('x1', tip.x);
    cursor.setAttribute('x2', tip.x);
    cursor.setAttribute('visibility', 'visible');
  }
  if (clientX == null) {
    const box = svgEl.getBoundingClientRect();
    clientX = box.left + tip.x;
    clientY = box.top + 20;
  }
  showTooltip(tip.body, clientX, clientY);
}

// The id of the key whose limits the tooltip shows, null when it shows something else.
let limitTip = null;

// Shows the limits of the key a limits mark belongs to, under the mark.
function showLimits(mark) {
  const k = findKey(mark.getAttribute('data-limits'));
  if (!k) return hideTooltip();
  const box = mark.getBoundingClientRect();
  showTooltip(h('div', { class: 'tt-lines' }, limitLines(k).map((l) => h('p', l))), box.left - 8, box.bottom - 6);
  limitTip = k.id;
}

// After a redraw: the limits tooltip follows the fresh figures while its mark is still
// hovered or focused, and goes otherwise.
function syncLimitTip() {
  if (limitTip == null || tooltip.hidden) return;
  const mark = [...app.querySelectorAll('[data-limits]')].find((el) => el.getAttribute('data-limits') === limitTip);
  if (mark && (mark === document.activeElement || mark.matches(':hover'))) showLimits(mark);
  else hideTooltip();
}

// ---------------------------------------------------------------- dialogs

let dialogSeq = 0;

function dialog({ title, wide = false, onClose } = {}) {
  const opener = document.activeElement;
  const id = `dlg-${++dialogSeq}`;
  const titleEl = h('h2', { id, class: 'dlg-title' }, title);
  const body = h('div', { class: 'dlg-body' });
  const err = h('p', { class: 'dlg-error', role: 'alert', hidden: true });
  const foot = h('div', { class: 'dlg-foot' });
  const x = h('button', { type: 'button', class: 'icon-btn', 'aria-label': t('common.close'), title: t('common.close') }, icon('x'));
  const el = h('dialog', { class: ['dlg', wide && 'dlg-wide'], 'aria-labelledby': id }, h('div', { class: 'dlg-head' }, titleEl, x), body, h('div', { class: 'dlg-bottom' }, err, foot));
  x.addEventListener('click', () => el.close());
  el.addEventListener('close', () => {
    el.remove();
    hideTooltip();
    if (opener && opener.isConnected && typeof opener.focus === 'function') opener.focus();
    else document.getElementById('page-title')?.focus();
    if (onClose) onClose();
  });
  document.body.append(el);
  el.showModal();
  return {
    el,
    setTitle: (v) => (titleEl.textContent = v),
    setBody: (...n) => body.replaceChildren(...n.flat().filter(Boolean)),
    setFoot: (...n) => foot.replaceChildren(...n.flat().filter(Boolean)),
    error: (msg) => {
      if (msg) {
        err.replaceChildren(icon('alert', 14), h('span', msg));
        err.hidden = false;
      } else {
        err.replaceChildren();
        err.hidden = true;
      }
    },
    close: () => el.close(),
    focusFirst: () => {
      const f = body.querySelector('input:not([type=hidden]):not([readonly]), select, textarea:not([readonly])') || foot.querySelector('.btn-primary') || x;
      f.focus();
    },
  };
}

async function busy(button, labelKey, fn) {
  const label = button.querySelector('span:last-child');
  const prev = label ? label.textContent : null;
  button.disabled = true;
  button.setAttribute('aria-busy', 'true');
  if (label && labelKey) label.textContent = t(labelKey);
  try {
    return await fn();
  } finally {
    button.disabled = false;
    button.removeAttribute('aria-busy');
    if (label && prev != null) label.textContent = prev;
  }
}

function confirmDialog({ title, body, confirmLabel, onConfirm, after }) {
  let confirmed = false;
  let result;
  const d = dialog({ title, onClose: () => confirmed && after && after(result) });
  const ok = btn(confirmLabel, { variant: 'danger' });
  const cancel = btn(t('common.cancel'));
  d.setBody(h('p', body));
  d.setFoot(cancel, ok);
  cancel.addEventListener('click', () => d.close());
  ok.addEventListener('click', async () => {
    d.error(null);
    try {
      result = await busy(ok, null, onConfirm);
      confirmed = true;
      d.close();
    } catch (e) {
      d.error(serverMessage(e));
    }
  });
  cancel.focus();
  return d;
}

function field(label, control, help, id) {
  return h('div', { class: 'field' }, h('label', { for: id, class: 'field-label' }, label), control, help ? h('p', { class: 'field-help', id: `${id}-help` }, help) : null);
}

function copyBlock(label, value, { multiline = false } = {}) {
  const id = `cp-${++dialogSeq}`;
  const control = multiline
    ? h('textarea', { id, class: 'code', readonly: true, wrap: 'off', rows: String(value.split(/\r?\n/).length + 1), spellcheck: 'false' })
    : h('input', { id, class: 'code', readonly: true, type: 'text', spellcheck: 'false' });
  control.value = value;
  const b = btn(t('common.copy'), {}, 'copy');
  const label_ = b.querySelector('span');
  let timer = null;
  b.addEventListener('click', async () => {
    const ok = await copyText(control.value, control);
    label_.textContent = ok ? t('common.copied') : t('common.copyManual');
    b.classList.toggle('is-copied', ok);
    clearTimeout(timer);
    timer = setTimeout(() => {
      label_.textContent = t('common.copy');
      b.classList.remove('is-copied');
    }, 2500);
  });
  return h('div', { class: 'field' }, h('label', { for: id, class: 'field-label' }, label), h('div', { class: 'copy-row' }, control, b));
}

// Pool picker for an account: checkboxes plus a free name. Returns { node, value() }.
function poolPicker(selected, idBase) {
  const chosen = new Set(selected);
  const options = [...new Set([...knownPools(), ...selected])];
  const list = h('div', { class: 'checks' });
  const draw = () =>
    list.replaceChildren(
      ...options.map((p, i) => {
        const cid = `${idBase}-${i}`;
        const cb = h('input', { type: 'checkbox', id: cid, checked: chosen.has(p) });
        cb.addEventListener('change', () => (cb.checked ? chosen.add(p) : chosen.delete(p)));
        return h('label', { class: 'check', for: cid }, cb, h('span', p));
      }),
    );
  draw();
  const nid = `${idBase}-new`;
  const input = h('input', { type: 'text', id: nid, placeholder: t('pools.newPh'), autocomplete: 'off', spellcheck: 'false', class: 'input-sm' });
  const add = btn(t('pools.add'), {}, 'plus');
  const err = h('p', { class: 'field-error', role: 'alert', hidden: true });
  const doAdd = () => {
    const v = input.value.trim().toLowerCase();
    if (!POOL_NAME.test(v)) {
      err.textContent = t('pools.invalid');
      err.hidden = false;
      return;
    }
    err.hidden = true;
    if (!options.includes(v)) options.push(v);
    chosen.add(v);
    input.value = '';
    draw();
  };
  add.addEventListener('click', doAdd);
  input.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      e.preventDefault();
      doAdd();
    }
  });
  const node = h('div', { class: 'pool-picker' }, list, h('div', { class: 'inline-add' }, h('label', { for: nid, class: 'sr-only' }, t('pools.new')), input, add), err);
  return { node, value: () => options.filter((p) => chosen.has(p)) };
}

// Ordered route editor: chips with move and remove buttons, plus an add select.
function routeEditor(route, idBase) {
  const items = [...route];
  const wrap = h('div', { class: 'route-editor' });
  const draw = (focusSel) => {
    const avail = knownPools().filter((p) => !items.includes(p));
    const sid = `${idBase}-add`;
    const sel = h('select', { id: sid, class: 'input-sm' }, avail.map((p) => h('option', { value: p }, p)));
    const add = btn(t('keys.form.addPool'), { disabled: !avail.length }, 'plus');
    add.addEventListener('click', () => {
      if (sel.value) {
        items.push(sel.value);
        draw(`#${sid}`);
      }
    });
    wrap.replaceChildren(
      h(
        'ol',
        { class: 'route-list' },
        items.map((p, i) => {
          const up = iconBtn(t('common.moveUp', { name: p }), 'up', { disabled: i === 0, 'data-r': `up-${i}` });
          const down = iconBtn(t('common.moveDown', { name: p }), 'down', { disabled: i === items.length - 1, 'data-r': `down-${i}` });
          const rm = iconBtn(t('common.remove', { name: p }), 'x', { 'data-r': `rm-${i}` });
          up.addEventListener('click', () => {
            [items[i - 1], items[i]] = [items[i], items[i - 1]];
            draw(`[data-r="up-${i - 1}"]`);
          });
          down.addEventListener('click', () => {
            [items[i + 1], items[i]] = [items[i], items[i + 1]];
            draw(`[data-r="down-${i + 1}"]`);
          });
          rm.addEventListener('click', () => {
            items.splice(i, 1);
            draw(`#${sid}`);
          });
          return h('li', { class: 'route-item' }, h('span', { class: 'chip-n' }, String(i + 1)), h('span', { class: 'route-name' }, p), h('span', { class: 'route-btns' }, up, down, rm));
        }),
      ),
      // replaceChildren would print a null child as the text "null".
      ...(avail.length ? [h('div', { class: 'inline-add' }, h('label', { for: sid, class: 'sr-only' }, t('keys.form.addPool')), sel, add)] : []),
    );
    if (focusSel) {
      const f = wrap.querySelector(focusSel);
      if (f && !f.disabled) f.focus();
      else wrap.querySelector('button:not([disabled]), select')?.focus();
    }
  };
  draw();
  return { node: wrap, value: () => [...items] };
}

// ---------------------------------------------------------------- account dialogs

// Hosts from which the browser and poolgate share one machine, so poolgate can receive the
// authorization on a loopback listener. `location.hostname` keeps the brackets of [::1].
const LOOPBACK_HOSTS = new Set(['localhost', '127.0.0.1', '[::1]', '::1']);
const LOGIN_POLL_MS = 1500;
// How long the result step of a sign-in waits for the account's first reading.
const READING_WAIT_MS = 40000;
const READING_POLL_MS = 2000;
// Leeway between the browser's clock and the server's when telling a reading made during
// this sign-in from an older one.
const CLOCK_SLACK_SECS = 120;

// Whether the account shows any figure: a quota window or, for an API key, a spend reading.
function measured(a) {
  if (isApiKey(a)) return a.spend?.reading_at != null;
  const q = a.quota || {};
  return q.five_hour?.utilization != null || q.seven_day?.utilization != null;
}

// Whether a reading, whatever its outcome, was recorded since `sinceSec`.
const probedSince = (a, sinceSec) => a.last_probe?.at != null && a.last_probe.at >= sinceSec - CLOCK_SLACK_SECS;

// Whether the account's figures are settled since `sinceSec`: it shows some, or its reading
// was answered or refused. A failed reading at sign-in is taken again by the server.
const readingSettled = (a, sinceSec) => measured(a) || (probedSince(a, sinceSec) && a.last_probe.outcome !== 'failed');

// Points a tab opened by the click at `url`. A cross-origin page reached this way cannot
// reach back: the tab's opener was cleared before it left about:blank.
function sendTab(tab, url) {
  if (!tab || tab.closed) return;
  try {
    tab.location.replace(url);
  } catch {
    tab.location.href = url;
  }
}

// First step of adding an account: which kind of account.
function openAddDialog() {
  const d = dialog({ title: t('add.title') });
  const choice = (kind, iconName, open) => {
    const b = h(
      'button',
      { type: 'button', class: 'kind-card' },
      h('span', { class: 'kind-icon', 'aria-hidden': 'true' }, icon(iconName, 18)),
      h('span', h('span', { class: 'radio-title' }, t(`add.kind.${kind}`)), h('span', { class: 'kind-help' }, t(`add.kind.${kind}Help`))),
    );
    b.addEventListener('click', () => {
      d.close();
      open();
    });
    return b;
  };
  const cancel = btn(t('common.cancel'));
  cancel.addEventListener('click', () => d.close());
  d.setBody(
    h('p', t('add.intro')),
    h(
      'div',
      { class: 'kind-cards', role: 'group', 'aria-label': t('add.legend') },
      choice('anthropic', 'user', () => openLoginDialog(null, 'anthropic')),
      choice('codex', 'user', () => openLoginDialog(null, 'codex')),
      choice('api', 'key', () => openApiKeyForm(null)),
    ),
  );
  d.setFoot(cancel);
  d.el.querySelector('.kind-card')?.focus();
}

function openLoginDialog(account, chosenProvider = 'anthropic') {
  const relogin = !!account;
  const provider = relogin ? providerOf(account) : chosenProvider;
  const codex = provider === 'codex';
  // Sent only for Codex: without `provider` the server takes the sign-in as Anthropic.
  const providerField = codex ? { provider: 'codex' } : {};
  // A text key, in its Codex form when the sign-in is one.
  const k = (key) => (codex && has(`${key}Codex`) ? `${key}Codex` : key);
  const mock = !!state.data.overview?.mock;
  const openedAt = nowSec();
  const before = new Set(accountsList().map((a) => a.account_uuid));
  const loopbackPage = LOOPBACK_HOSTS.has(location.hostname);
  // `server`: poolgate receives the authorization itself; `paste`: the user brings the code back.
  let mode = loopbackPage ? 'server' : 'paste';
  // Shown in paste mode when the server is on another machine than this browser.
  let cliHint = !loopbackPage;
  // Set when poolgate could not take the fixed Codex callback port.
  let portBusy = false;
  let start = null;
  let code = '';
  let closed = false;
  let finished = false;
  let pollTimer = null;
  const picker = relogin ? null : poolPicker(['default'], 'login-pool');
  const d = dialog({
    title: relogin ? t('login.dlg.reloginTitle', { name: account.name }) : t(k('login.dlg.addTitle')),
    wide: true,
    onClose: () => {
      closed = true;
      clearTimeout(pollTimer);
      // A sign-in left pending keeps its callback listener (port 1455 for ChatGPT) until it
      // expires, so closing the dialog ends it.
      if (start && !finished) del(`/api/accounts/login/${encodeURIComponent(start.login_id)}`).catch(() => {});
      refresh();
    },
  });

  const pools = () => {
    const v = picker ? picker.value() : [];
    return v.length ? v : ['default'];
  };
  const target = () => (relogin ? { account_id: account.id } : { pools: pools() });
  const cancelBtn = () => {
    const b = btn(t('common.cancel'));
    b.addEventListener('click', () => d.close());
    return b;
  };
  const restartBtn = (labelKey = 'login.dlg.restart', params) => {
    const b = btn(t(labelKey, params), { variant: 'primary' }, 'rotate');
    b.addEventListener('click', () => {
      d.close();
      openLoginDialog(account, provider);
    });
    return b;
  };

  const steps = (n) =>
    h(
      'ol',
      { class: 'steps' },
      ['step1', mode === 'server' ? 'step2wait' : codex ? 'step2Codex' : 'step2', 'step3'].map((key, j) => {
        const i = j + 1;
        return h('li', { class: ['step', i === n && 'is-current', i < n && 'is-done'], 'aria-current': i === n ? 'step' : null }, h('span', { class: 'step-n' }, i < n ? icon('check', 12) : String(i)), h('span', t(`login.dlg.${key}`)));
      }),
    );
  const mockNote = () => (mock ? h('p', { class: 'note note-mock' }, icon('flask', 16), h('span', t('login.dlg.mock'))) : null);
  const intro = () => h('p', relogin ? t('login.dlg.reloginIntro', { email: account.email || account.name }) : t(k(mode === 'server' ? 'login.dlg.introServer' : 'login.dlg.intro')));
  const poolsField = () => (picker ? h('fieldset', { class: 'field' }, h('legend', { class: 'field-label' }, t('login.dlg.pools')), picker.node, h('p', { class: 'field-help' }, t('login.dlg.poolsHelp'))) : null);
  const cliBlock = () => {
    if (!cliHint) return null;
    const cmd = codex ? `poolgate login --provider codex --server ${location.origin}` : `poolgate login --server ${location.origin}`;
    return h(
      'section',
      { class: 'cli-hint' },
      h('h3', { class: 'sub-title' }, t('login.dlg.cli')),
      h('p', { class: 'small' }, t('login.dlg.cliIntro')),
      copyBlock(t('login.dlg.cliCmd'), relogin ? `${cmd} --account ${account.id}` : cmd),
      h('p', { class: 'field-help' }, t('login.dlg.cliToken')),
      codex ? h('p', { class: 'field-help' }, t('login.dlg.cliPortCodex')) : null,
    );
  };

  // A failed sign-in, from a finish answer or from polling. Restartable failures can only be
  // fixed by a new sign-in.
  const fail = (err, footBefore = []) => {
    if (err instanceof ApiError && err.status === 401) return;
    let msg;
    if (err.code === 'account_mismatch' && relogin) {
      msg = err.signedInAs ? t('err.loginMismatchKnown', { other: err.signedInAs.name, name: account.name, email: account.email || account.name }) : t('err.loginMismatch');
    } else {
      msg = serverMessage(err, { login: true });
    }
    // A settled sign-in waits for nothing more: the waiting step goes away.
    if (finished) d.setBody(steps(2), mockNote());
    d.error(msg);
    const restartable = finished || err.code === 'not_found' || err.code === 'invalid_grant' || err.code === 'account_mismatch' || err.reason === 'state_mismatch';
    if (restartable) {
      const again = err.code === 'account_mismatch' && relogin ? restartBtn('login.dlg.retrySame', { name: account.name }) : restartBtn();
      d.setFoot(...footBefore, cancelBtn(), again);
      again.focus();
    }
    return restartable;
  };

  // Code field and its submit button; `onDone` runs with the account view.
  const codeForm = ({ withPools, footExtra = [] }) => {
    const cid = `login-code-${++dialogSeq}`;
    const input = h('input', { id: cid, type: 'text', autocomplete: 'off', spellcheck: 'false', class: 'code', 'aria-describedby': `${cid}-help`, value: code });
    input.addEventListener('input', () => (code = input.value));
    const formId = `form-${++dialogSeq}`;
    const submit = h('button', { type: 'submit', form: formId, class: 'btn btn-primary' }, h('span', t('login.dlg.finish')));
    const form = h('form', { class: 'form', id: formId, novalidate: true }, field(t(k('login.dlg.code')), input, t(k('login.dlg.codeHelp')), cid), withPools ? poolsField() : null);
    form.addEventListener('submit', async (e) => {
      e.preventDefault();
      d.error(null);
      const v = input.value.trim();
      if (!v) {
        d.error(t(k('login.dlg.codeEmpty')));
        input.focus();
        return;
      }
      try {
        const body = { login_id: start.login_id, code: v, ...target() };
        const acc = await busy(submit, 'login.dlg.finishing', () => post('/api/accounts/login/finish', body));
        code = '';
        if (!closed) done(acc);
      } catch (err) {
        if (closed || finished) return;
        if (!fail(err, footExtra)) input.focus();
      }
    });
    return { form, input, submit };
  };

  // ---- paste flow

  const pasteStep1 = () => {
    d.error(null);
    const open = btn(t('login.dlg.open'), { variant: 'primary', disabled: !start }, 'external');
    open.addEventListener('click', () => {
      if (start) window.open(start.authorize_url, '_blank', 'noopener,noreferrer');
    });
    const next = btn(t('common.next'), { disabled: !start });
    next.addEventListener('click', pasteStep2);
    d.setBody(
      steps(1),
      mockNote(),
      portBusy ? h('p', { class: 'note note-warn' }, icon('alert', 16), h('span', t('err.loginPortInUse'))) : null,
      intro(),
      h('div', { class: 'cta-row' }, open),
      start ? copyBlock(t('login.dlg.link'), start.authorize_url) : h('p', { class: 'muted' }, t('login.dlg.starting')),
      cliBlock(),
    );
    d.setFoot(cancelBtn(), next);
    if (start) open.focus();
  };

  const pasteStep2 = () => {
    d.error(null);
    const back = btn(t('common.back'));
    back.addEventListener('click', pasteStep1);
    const { form, input, submit } = codeForm({ withPools: true, footExtra: [back] });
    d.setBody(steps(2), mockNote(), form);
    d.setFoot(back, submit);
    input.focus();
  };

  const startPaste = () => {
    mode = 'paste';
    start = null;
    pasteStep1();
    post('/api/accounts/login/start', { ...providerField, callback: 'paste', ...(relogin ? { account_id: account.id } : {}) })
      .then((r) => {
        start = r;
        if (!closed) pasteStep1();
      })
      .catch((e) => {
        if (closed) return;
        if (e instanceof ApiError && e.status === 401) return;
        d.error(serverMessage(e, { login: true }));
        const retry = restartBtn('common.retry');
        d.setFoot(cancelBtn(), retry);
        retry.focus();
      });
  };

  // ---- loopback flow

  const serverStep1 = () => {
    d.error(null);
    const open = btn(t('login.dlg.open'), { variant: 'primary' }, 'external');
    open.addEventListener('click', () => authorize(open));
    d.setBody(steps(1), mockNote(), intro(), poolsField(), h('div', { class: 'cta-row' }, open));
    d.setFoot(cancelBtn());
    open.focus();
  };

  const authorize = async (button) => {
    d.error(null);
    // Opened during the click so the browser allows it; it gets its address once poolgate answers.
    const tab = window.open('about:blank', '_blank');
    if (tab) tab.opener = null;
    let r;
    try {
      r = await busy(button, 'login.dlg.starting', () => post('/api/accounts/login/start', { ...providerField, callback: 'server', ...target() }));
    } catch (e) {
      tab?.close();
      if (closed) return;
      if (e instanceof ApiError && e.code === 'loopback_unavailable') {
        cliHint = true;
        startPaste();
        return;
      }
      if (e instanceof ApiError && e.code === 'port_in_use') {
        portBusy = true;
        startPaste();
        return;
      }
      if (e instanceof ApiError && e.status === 401) return;
      d.error(serverMessage(e, { login: true }));
      return;
    }
    if (closed) {
      tab?.close();
      return;
    }
    start = r;
    sendTab(tab, r.browser_url || r.authorize_url);
    waitStep(!tab);
    poll();
  };

  const waitStep = (blocked) => {
    d.error(null);
    const reopen = h(
      'a',
      { href: start.browser_url || start.authorize_url, target: '_blank', rel: 'noopener noreferrer', class: ['btn', blocked ? 'btn-primary' : 'btn-secondary'] },
      icon('external'),
      h('span', t(blocked ? 'login.dlg.open' : 'login.dlg.reopen')),
    );
    const { form, submit } = codeForm({ withPools: false });
    d.setBody(
      steps(2),
      mockNote(),
      h('div', { class: 'waiting', role: 'status' }, h('span', { class: 'spinner', 'aria-hidden': 'true' }), h('span', t('login.dlg.waiting'))),
      h('p', { class: 'muted small' }, t('login.dlg.waitingHelp')),
      blocked ? h('p', t('login.dlg.blocked')) : null,
      h('div', { class: 'cta-row' }, reopen),
      h(
        'details',
        { class: 'paste-fallback' },
        h('summary', t(k('login.dlg.pasteToggle'))),
        h('div', { class: 'paste-body' }, h('p', { class: 'small' }, t(k('login.dlg.pasteIntro'))), copyBlock(t('login.dlg.pasteLink'), start.authorize_url), form, h('div', { class: 'btn-row' }, submit)),
      ),
    );
    d.setFoot(cancelBtn());
    if (blocked) reopen.focus();
  };

  const poll = () => {
    clearTimeout(pollTimer);
    pollTimer = setTimeout(async () => {
      if (closed || finished || !start) return;
      let st;
      try {
        st = await get(`/api/accounts/login/${encodeURIComponent(start.login_id)}`);
      } catch (e) {
        if (closed || finished) return;
        if (e instanceof ApiError && e.status === 404) {
          finished = true;
          fail(new ApiError(404, 'not_found', t('err.loginExpired')));
          return;
        }
        if (e instanceof ApiError && e.status === 401) return;
        poll();
        return;
      }
      if (closed || finished) return;
      if (st?.status === 'done' && st.account) {
        done(st.account, st.created);
      } else if (st?.status === 'failed') {
        finished = true;
        fail(errorFromBody(st.error, 400));
      } else if (st?.status === 'expired') {
        finished = true;
        fail(new ApiError(404, 'not_found', t('err.loginExpired')));
      } else {
        poll();
      }
    }, LOGIN_POLL_MS);
  };

  // ---- result

  const done = (acc, created) => {
    finished = true;
    clearTimeout(pollTimer);
    d.error(null);
    const replaced = created === true ? false : created === false ? true : before.has(acc.account_uuid);
    const close = btn(t('common.close'), { variant: 'primary' });
    close.addEventListener('click', () => d.close());
    const again = !relogin ? btn(t('login.dlg.addAnother')) : null;
    if (again)
      again.addEventListener('click', () => {
        d.close();
        openLoginDialog(null, provider);
      });
    const show = (view, reading) => {
      const now = nowSec();
      d.setBody(
        steps(3),
        h(
          'div',
          { class: 'result' },
          h('div', { class: 'result-icon' }, icon('check', 22)),
          h('div', h('h3', t('login.dlg.done')), h('p', replaced ? t('login.dlg.doneReplaced', { name: view.name }) : t('login.dlg.doneBody', { name: view.name }))),
        ),
        h(
          'dl',
          { class: 'facts' },
          h('dt', t('acc.col.account')),
          h('dd', view.name, ' ', providerBadge(view)),
          h('dt', t('acc.col.email')),
          h('dd', view.email || t('acc.email.none')),
          h('dt', t('acc.col.plan')),
          h('dd', tierLabel(view.tier)),
          h('dt', t('acc.col.pools')),
          h('dd', chips(view.pools)),
          h('dt', t('acc.col.state')),
          h('dd', stateBadge(view, now)),
          h('dt', t('acc.signin.label')),
          h('dd', signinValidity(view, now)),
        ),
        h(
          'div',
          { class: 'result-quota' },
          h('div', { class: 'quota-meters' }, accountMeters(view, now)),
          reading ? h('div', { class: 'waiting small', role: 'status' }, h('span', { class: 'spinner', 'aria-hidden': 'true' }), h('span', t('acc.probe.reading'))) : probeNote(view, now),
          deniedNote(view, now),
        ),
      );
    };
    show(acc, false);
    d.setFoot(again, close);
    close.focus();
    followReading(acc, show);
  };

  // The server reads a new account's figures at sign-in and waits a few seconds for them; a
  // slower reading, and a failed one taken again, go on in the background. The result step
  // follows them, and asks for one reading itself only when none was recorded in that time.
  const followReading = async (acc, show) => {
    if (readingSettled(acc, openedAt) || !probeSupported(acc) || acc.state === 'needs_login') return;
    show(acc, true);
    let view = acc;
    const deadline = Date.now() + READING_WAIT_MS;
    try {
      while (Date.now() < deadline) {
        await new Promise((resolve) => setTimeout(resolve, READING_POLL_MS));
        if (closed) return;
        const list = await get('/api/accounts');
        view = (Array.isArray(list) && list.find((a) => a.id === acc.id)) || view;
        if (readingSettled(view, openedAt)) break;
      }
      if (!readingSettled(view, openedAt) && !probedSince(view, openedAt) && !closed) view = await post(`/api/accounts/${encodeURIComponent(acc.id)}/probe`);
    } catch {
      // The figures stay as the sign-in returned them; the accounts page keeps refreshing.
    }
    if (!closed) show(view, false);
  };

  if (mode === 'server') serverStep1();
  else startPaste();
}

function openAccountEdit(acc, { poolsOnly = false } = {}) {
  if (isApiKey(acc) && !poolsOnly) {
    openApiKeyForm(acc);
    return;
  }
  const d = dialog({ title: poolsOnly ? t('acc.pools.title', { name: acc.name }) : t('acc.edit.title', { name: acc.name }) });
  const nameIn = h('input', { id: 'acc-name', type: 'text', value: acc.name, autocomplete: 'off', maxlength: '64' });
  const prioIn = h('input', { id: 'acc-prio', type: 'number', value: String(acc.priority), step: '1', class: 'input-num', 'aria-describedby': 'acc-prio-help' });
  const picker = poolPicker(acc.pools, 'acc-pools');
  const formId = `form-${++dialogSeq}`;
  const save = h('button', { type: 'submit', form: formId, class: 'btn btn-primary' }, h('span', t('common.save')));
  const cancel = btn(t('common.cancel'));
  cancel.addEventListener('click', () => d.close());
  const form = h(
    'form',
    { class: 'form', id: formId, novalidate: true },
    poolsOnly ? null : field(t('acc.edit.name'), nameIn, null, 'acc-name'),
    poolsOnly ? null : field(t('acc.edit.priority'), prioIn, t('acc.edit.priorityHelp'), 'acc-prio'),
    h('fieldset', { class: 'field' }, h('legend', { class: 'field-label' }, t('acc.edit.pools')), picker.node, h('p', { class: 'field-help' }, t('acc.edit.poolsHelp'))),
  );
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    d.error(null);
    const body = { pools: picker.value() };
    if (!body.pools.length) return d.error(t('acc.edit.poolsEmpty'));
    if (!poolsOnly) {
      const name = nameIn.value.trim();
      const prio = Number.parseInt(prioIn.value, 10);
      if (!name) return d.error(t('keys.form.nameRequired'));
      body.name = name;
      if (Number.isFinite(prio)) body.priority = prio;
    }
    try {
      const r = await busy(save, 'common.saving', () => patch(`/api/accounts/${encodeURIComponent(acc.id)}`, body));
      d.close();
      toast(t('acc.saved', { name: r.name }));
      refresh();
    } catch (err) {
      d.error(serverMessage(err));
    }
  });
  d.setBody(form);
  d.setFoot(cancel, save);
  d.focusFirst();
}

// ---------------------------------------------------------------- API-key accounts

const OPENROUTER_BASE = 'https://openrouter.ai/api';
const MAX_ACCOUNT_CAP_USD = 10000;
// Mirrors the server: lists of at most 64 entries, patterns and model names of 1 to 128
// printable ASCII characters, field names of at most 64.
const MAX_API_LIST_LEN = 64;
const PRINTABLE_128 = /^[\x20-\x7e]{1,128}$/;
const FIELD_NAME = /^[\x21-\x7e]{1,64}$/;
const MAX_PRICE_MICROS = 1_000_000_000;

// Non-empty trimmed lines of a text area.
const textLines = (text) =>
  String(text)
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean);

// A decimal amount typed with a dot or a comma, as integer micro-USD; null when it is not a
// number or has more than 6 decimals.
function usdToMicros(text) {
  const v = String(text).trim().replace(',', '.');
  if (!/^\d+(\.\d+)?$/.test(v)) return null;
  const micros = Number(v) * 1e6;
  const whole = Math.round(micros);
  return Number.isFinite(micros) && Math.abs(micros - whole) < 1e-3 ? whole : null;
}

const microsText = (m) => String(m / 1e6);

function isLoopbackHost(host) {
  const hn = host.toLowerCase();
  return hn === 'localhost' || hn === '[::1]' || /^127\.\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(hn);
}

// Mirrors the server's rules for an upstream base, so the message can be given in the
// console's language.
function apiBaseProblem(raw) {
  let u;
  try {
    u = new URL(raw);
  } catch {
    return t('err.apiBase');
  }
  if (raw.endsWith('/') || !u.hostname || u.username || u.password || u.search || u.hash || /[?#]/.test(raw)) return t('err.apiBase');
  if (u.protocol === 'https:') return null;
  if (u.protocol === 'http:' && isLoopbackHost(u.hostname)) return null;
  return t('err.apiBase');
}

// `{ value }` or `{ error }` for each list the form edits.
function parsePatterns(text) {
  const list = textLines(text);
  const bad = list.find((p) => !PRINTABLE_128.test(p));
  if (bad) return { error: t('err.apiPattern', { p: bad }) };
  if (list.length > MAX_API_LIST_LEN) return { error: t('err.apiModels') };
  return { value: list };
}

function parseFields(text) {
  const list = textLines(text);
  const bad = list.find((f) => !FIELD_NAME.test(f));
  if (bad) return { error: t('err.apiField', { f: bad }) };
  if (list.length > MAX_API_LIST_LEN) return { error: t('err.apiModels') };
  return { value: list };
}

function parseModelMap(text) {
  const map = {};
  const list = textLines(text);
  for (let i = 0; i < list.length; i++) {
    const at = list[i].indexOf('=');
    const from = at < 0 ? '' : list[i].slice(0, at).trim();
    const to = at < 0 ? '' : list[i].slice(at + 1).trim();
    if (!PRINTABLE_128.test(from) || !PRINTABLE_128.test(to)) return { error: t('err.apiMap', { n: i + 1 }) };
    map[from] = to;
  }
  if (Object.keys(map).length > MAX_API_LIST_LEN) return { error: t('err.apiModels') };
  return { value: map };
}

// One price rule per line: pattern, then input, output, cache read and cache write in USD per
// million tokens. Sent as integer micro-USD per million tokens.
function parsePrices(text) {
  const rules = [];
  const list = textLines(text);
  for (let i = 0; i < list.length; i++) {
    const parts = list[i].split(/\s+/);
    const pattern = parts[0];
    const amounts = parts.slice(1).map(usdToMicros);
    if (parts.length !== 5 || !PRINTABLE_128.test(pattern) || amounts.some((m) => m == null || m > MAX_PRICE_MICROS)) return { error: t('err.apiPrices', { n: i + 1 }) };
    const [input, output, cache_read, cache_write] = amounts;
    rules.push({ pattern, input, output, cache_read, cache_write });
  }
  if (rules.length > MAX_API_LIST_LEN) return { error: t('err.apiModels') };
  return { value: rules };
}

const pricesText = (rules) => (rules || []).map((r) => [r.pattern, microsText(r.input), microsText(r.output), microsText(r.cache_read), microsText(r.cache_write)].join(' ')).join('\n');
const mapText = (map) =>
  Object.entries(map || {})
    .map(([k, v]) => `${k} = ${v}`)
    .join('\n');

const sameJson = (a, b) => JSON.stringify(a) === JSON.stringify(b);

// Adds an API-key account (`acc` null) or edits one: name, pools, priority and every API field.
// The key is typed into a password field, sent once, and never shown again.
function openApiKeyForm(acc) {
  const creating = !acc;
  const api = acc?.api || {};
  let vendor = api.vendor || 'openrouter';
  const d = dialog({ title: creating ? t('api.title') : t('api.editTitle', { name: acc.name }), wide: true });
  const uid = `api-${++dialogSeq}`;
  const id = (n) => `${uid}-${n}`;
  const area = (n, value, rows = 3) => {
    const el = h('textarea', { id: id(n), rows: String(rows), class: 'code', wrap: 'off', spellcheck: 'false', 'aria-describedby': `${id(n)}-help` });
    el.value = value;
    return el;
  };
  const presetSel = h(
    'select',
    { id: id('preset'), disabled: !creating },
    ['openrouter', 'custom'].map((v) => h('option', { value: v, selected: v === vendor }, t(`api.preset.${v}`))),
  );
  const nameIn = h('input', { id: id('name'), type: 'text', autocomplete: 'off', maxlength: '64', placeholder: t('api.namePh') });
  nameIn.value = acc?.name ?? '';
  const baseIn = h('input', { id: id('base'), type: 'url', autocomplete: 'off', spellcheck: 'false', class: 'mono', 'aria-describedby': `${id('base')}-help` });
  baseIn.value = api.upstream_base || OPENROUTER_BASE;
  const authSel = h(
    'select',
    { id: id('auth') },
    ['bearer', 'x_api_key'].map((v) => h('option', { value: v, selected: v === (api.auth_scheme || 'bearer') }, t(`api.auth.${v}`))),
  );
  // Never given a `value` attribute: the key lives in the field's state only.
  const keyIn = h('input', { id: id('key'), type: 'password', autocomplete: 'off', spellcheck: 'false', 'aria-describedby': `${id('key')}-help` });
  const capIn = h('input', { id: id('cap'), type: 'text', inputmode: 'decimal', autocomplete: 'off', class: 'input-num', 'aria-describedby': `${id('cap')}-help` });
  capIn.value = api.daily_cap_usd != null ? String(api.daily_cap_usd) : '';
  const capUnit = h('span', { class: 'muted' });
  const modelsIn = area('models', (api.models || []).join('\n'));
  const directIn = area('direct', (api.direct_models || []).join('\n'));
  const mapIn = area('map', mapText(api.model_map));
  const stripIn = area('strip', creating ? 'metadata' : (api.strip_request_fields || []).join('\n'), 2);
  const pricesIn = area('prices', pricesText(api.prices));
  const prioIn = h('input', { id: id('prio'), type: 'number', step: '1', class: 'input-num', 'aria-describedby': `${id('prio')}-help` });
  prioIn.value = String(acc?.priority ?? 0);
  const picker = poolPicker(acc?.pools ?? ['default'], id('pools'));
  const baseHelp = h('p', { class: 'field-help', id: `${id('base')}-help` });
  const authField = field(t('api.auth'), authSel, null, id('auth'));

  // The preset decides the base URL, the key header and the default stripped fields.
  const applyPreset = (fresh) => {
    const openrouter = vendor === 'openrouter';
    baseIn.readOnly = openrouter;
    if (openrouter) baseIn.value = OPENROUTER_BASE;
    else if (fresh && baseIn.value === OPENROUTER_BASE) baseIn.value = '';
    baseHelp.textContent = t(openrouter ? 'api.baseHelpOpenrouter' : 'api.baseHelpCustom');
    authField.hidden = openrouter;
    if (fresh) {
      authSel.value = openrouter ? 'bearer' : 'x_api_key';
      stripIn.value = openrouter ? 'metadata' : '';
    }
    capUnit.textContent = t(openrouter ? 'api.capUnitOpenrouter' : 'api.capUnit');
  };
  presetSel.addEventListener('change', () => {
    vendor = presetSel.value;
    applyPreset(true);
  });
  applyPreset(false);

  const formId = `form-${++dialogSeq}`;
  const submit = h('button', { type: 'submit', form: formId, class: 'btn btn-primary' }, h('span', creating ? t('api.submit') : t('common.save')));
  const cancel = btn(t('common.cancel'));
  cancel.addEventListener('click', () => d.close());
  const help = (n, key) => h('p', { class: 'field-help', id: `${id(n)}-help` }, t(key));
  const form = h(
    'form',
    { class: 'form', id: formId, novalidate: true },
    h('p', { class: 'note note-warn' }, icon('alert', 16), h('span', t('api.note'))),
    h('div', { class: 'two-col two-col-wide' }, field(t('api.preset'), presetSel, null, id('preset')), field(t('api.name'), nameIn, null, id('name'))),
    h('div', { class: 'field' }, h('label', { for: id('base'), class: 'field-label' }, t('api.base')), baseIn, baseHelp),
    authField,
    h('div', { class: 'field' }, h('label', { for: id('key'), class: 'field-label' }, t(creating ? 'api.key' : 'api.keyNew')), keyIn, help('key', creating ? 'api.keyHelp' : 'api.keyNewHelp')),
    h('div', { class: 'field' }, h('label', { for: id('cap'), class: 'field-label' }, t('api.cap')), h('div', { class: 'inline-add' }, capIn, capUnit), help('cap', 'api.capHelp')),
    h('div', { class: 'two-col two-col-wide' }, h('div', { class: 'field' }, h('label', { for: id('models'), class: 'field-label' }, t('api.models')), modelsIn, help('models', 'api.modelsHelp')), h('div', { class: 'field' }, h('label', { for: id('direct'), class: 'field-label' }, t('api.direct')), directIn, help('direct', 'api.directHelp'))),
    h('div', { class: 'field' }, h('label', { for: id('map'), class: 'field-label' }, t('api.map')), mapIn, help('map', 'api.mapHelp')),
    h('div', { class: 'field' }, h('label', { for: id('strip'), class: 'field-label' }, t('api.strip')), stripIn, help('strip', 'api.stripHelp')),
    h('div', { class: 'field' }, h('label', { for: id('prices'), class: 'field-label' }, t('api.prices')), pricesIn, help('prices', 'api.pricesHelp')),
    h('div', { class: 'field' }, h('label', { for: id('prio'), class: 'field-label' }, t('acc.edit.priority')), prioIn, help('prio', 'acc.edit.priorityHelp')),
    h('fieldset', { class: 'field' }, h('legend', { class: 'field-label' }, t('acc.edit.pools')), picker.node, h('p', { class: 'field-help' }, t('acc.edit.poolsHelp'))),
  );

  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    d.error(null);
    const fail = (msg, el) => {
      d.error(msg);
      el?.focus();
    };
    const name = nameIn.value.trim();
    if (!name) return fail(t('keys.form.nameRequired'), nameIn);
    const base = baseIn.value.trim();
    if (vendor !== 'openrouter') {
      const problem = apiBaseProblem(base);
      if (problem) return fail(problem, baseIn);
    }
    const key = keyIn.value.trim();
    if (creating && !key) return fail(t('api.keyRequired'), keyIn);
    const capMicros = usdToMicros(capIn.value);
    if (capMicros == null || capMicros <= 0 || capMicros > MAX_ACCOUNT_CAP_USD * 1e6) return fail(t('err.apiCap'), capIn);
    const models = parsePatterns(modelsIn.value);
    if (models.error) return fail(models.error, modelsIn);
    const direct = parsePatterns(directIn.value);
    if (direct.error) return fail(direct.error, directIn);
    const map = parseModelMap(mapIn.value);
    if (map.error) return fail(map.error, mapIn);
    const strip = parseFields(stripIn.value);
    if (strip.error) return fail(strip.error, stripIn);
    const prices = parsePrices(pricesIn.value);
    if (prices.error) return fail(prices.error, pricesIn);
    const pools = picker.value();
    if (!pools.length) return fail(t('acc.edit.poolsEmpty'));
    const prio = Number.parseInt(prioIn.value, 10);
    const cap = capMicros / 1e6;
    const fields = { models: models.value, direct_models: direct.value, model_map: map.value, strip_request_fields: strip.value, prices: prices.value };
    try {
      if (creating) {
        const body = { name, vendor, api_key: key, daily_cap_usd: cap, pools, ...fields };
        if (vendor !== 'openrouter') {
          body.upstream_base = base;
          body.auth_scheme = authSel.value;
        }
        if (Number.isFinite(prio)) body.priority = prio;
        const r = await busy(submit, 'api.checking', () => post('/api/accounts/apikey', body));
        keyIn.value = '';
        d.close();
        toast(t('api.created', { name: r?.name ?? name }));
      } else {
        const body = {};
        if (name !== acc.name) body.name = name;
        if (!sameJson(pools, acc.pools)) body.pools = pools;
        if (Number.isFinite(prio) && prio !== acc.priority) body.priority = prio;
        if (vendor !== 'openrouter' && base !== api.upstream_base) body.upstream_base = base;
        if (vendor !== 'openrouter' && authSel.value !== api.auth_scheme) body.auth_scheme = authSel.value;
        if (key) body.api_key = key;
        if (api.daily_cap_usd == null || usdToMicros(String(api.daily_cap_usd)) !== capMicros) body.daily_cap_usd = cap;
        if (!sameJson(fields.models, api.models || [])) body.models = fields.models;
        if (!sameJson(fields.direct_models, api.direct_models || [])) body.direct_models = fields.direct_models;
        if (!sameJson(fields.model_map, api.model_map || {})) body.model_map = fields.model_map;
        if (!sameJson(fields.strip_request_fields, api.strip_request_fields || [])) body.strip_request_fields = fields.strip_request_fields;
        if (!sameJson(fields.prices, api.prices || [])) body.prices = fields.prices;
        if (!Object.keys(body).length) {
          d.close();
          return;
        }
        const r = await busy(submit, 'common.saving', () => patch(`/api/accounts/${encodeURIComponent(acc.id)}`, body));
        keyIn.value = '';
        d.close();
        toast(t('acc.saved', { name: r?.name ?? name }));
      }
      refresh();
    } catch (err) {
      if (err instanceof ApiError && err.status === 401) return;
      d.error(serverMessage(err));
    }
  });
  d.setBody(form);
  d.setFoot(cancel, submit);
  (creating ? presetSel : keyIn).focus();
}

// ---------------------------------------------------------------- key limits

// The limits a device key may carry, with the bounds the server checks them against.
const MAX_ALLOWED_SOURCES = 16;
const NUMBER_LIMITS = [
  { name: 'max_in_flight', label: 'keys.limits.inFlight', help: 'keys.limits.inFlightHelp', max: 1024 },
  { name: 'requests_per_minute', label: 'keys.limits.perMinute', help: 'keys.limits.perMinuteHelp', max: 100000 },
  { name: 'tokens_per_day', label: 'keys.limits.perDay', help: 'keys.limits.perDayHelp', max: 1e12 },
];
const LIMIT_NAMES = ['allowed_sources', ...NUMBER_LIMITS.map((l) => l.name)];

const hasLimits = (k) => (k.allowed_sources?.length ?? 0) > 0 || NUMBER_LIMITS.some((l) => k[l.name] != null);

// The key's limits, one line each, with what it uses of them now.
function limitLines(k) {
  const lines = [];
  if (k.allowed_sources?.length) lines.push(t('keys.limits.sourcesLine', { list: k.allowed_sources.join(', ') }));
  if (k.max_in_flight != null) lines.push(t('keys.limits.inFlightLine', { max: fmt.int(k.max_in_flight), now: fmt.int(k.in_flight ?? 0) }));
  if (k.requests_per_minute != null) lines.push(t('keys.limits.perMinuteLine', { max: fmt.int(k.requests_per_minute), now: fmt.int(k.requests_last_minute ?? 0) }));
  if (k.tokens_per_day != null) lines.push(t('keys.limits.perDayLine', { max: fmt.int(k.tokens_per_day), now: fmt.int(k.tokens_today ?? 0) }));
  return lines;
}

// A limit as typed: null when empty, NaN unless a whole number from 1 to `max`. Spaces and
// underscores between digit groups are ignored.
function limitNumber(text, max) {
  const v = String(text).replace(/[\s_]/g, '');
  if (!v) return null;
  if (!/^\d+$/.test(v)) return NaN;
  const n = Number(v);
  return n >= 1 && n <= max ? n : NaN;
}

// Why a line of the allowed sources is not an address range as the server reads them, or
// null. The server has the last word; this gives the common mistakes in the console's language.
function sourceProblem(text) {
  const slash = text.indexOf('/');
  const addr = slash < 0 ? text : text.slice(0, slash);
  const prefix = slash < 0 ? null : text.slice(slash + 1);
  if (prefix != null && !/^\d{1,3}$/.test(prefix)) return 'line';
  let width;
  if (/^\d{1,3}(\.\d{1,3}){3}$/.test(addr)) {
    if (addr.split('.').some((o) => Number(o) > 255 || (o.length > 1 && o.startsWith('0')))) return 'line';
    width = 32;
  } else if (addr.includes(':') && !/[[\]%]/.test(addr)) {
    try {
      new URL(`http://[${addr}]/`);
    } catch {
      return 'line';
    }
    width = 128;
  } else {
    return 'line';
  }
  return prefix != null && Number(prefix) > width ? 'prefix' : null;
}

// The "Limits" group of the key dialog. `read()` gives the limits as typed, or the first
// problem; `body(cur)` turns them into the fields of a request: for a new key, the limits set;
// for a key that has some, those that changed, null clearing one.
function limitsGroup(cur) {
  const uid = `lim-${++dialogSeq}`;
  const slots = {};
  const fieldOf = (name, labelKey, helpKey, control) => {
    const id = `${uid}-${name}`;
    control.id = id;
    control.setAttribute('aria-describedby', `${id}-help`);
    const err = h('p', { class: 'field-error', id: `${id}-err`, role: 'alert', hidden: true });
    slots[name] = { control, err, id };
    // The error comes right under the control, where it shows when the control takes focus.
    return h('div', { class: 'field' }, h('label', { for: id, class: 'field-label' }, t(labelKey)), control, err, h('p', { class: 'field-help', id: `${id}-help` }, t(helpKey)));
  };
  const sources = h('textarea', { rows: '3', class: 'mono', wrap: 'off', spellcheck: 'false', autocomplete: 'off', placeholder: '192.168.1.0/24' });
  sources.value = (cur?.allowed_sources || []).join('\n');
  const numbers = NUMBER_LIMITS.map((l) => {
    const input = h('input', { type: 'text', inputmode: 'numeric', autocomplete: 'off', spellcheck: 'false', class: ['input-num', l.name === 'tokens_per_day' && 'input-num-wide'] });
    input.value = cur?.[l.name] != null ? String(cur[l.name]) : '';
    return fieldOf(l.name, l.label, l.help, input);
  });
  const node = h(
    'fieldset',
    { class: 'field limit-fields' },
    h('legend', { class: 'field-label' }, t('keys.limits')),
    h('p', { class: 'field-help' }, t('keys.limits.intro')),
    fieldOf('allowed_sources', 'keys.limits.sources', 'keys.limits.sourcesHelp', sources),
    h('div', { class: 'limit-numbers' }, numbers),
  );
  // The line of the text box each entry sent comes from, so that the server's "entry N" can
  // be told as a line of the box.
  let lines = [];
  const read = () => {
    const entries = sources.value.split(/\r?\n/).map((text, i) => ({ text: text.trim(), line: i + 1 })).filter((e) => e.text);
    lines = entries.map((e) => e.line);
    if (entries.length > MAX_ALLOWED_SOURCES) return { error: ['allowed_sources', t('keys.limits.errSourcesMany', { max: MAX_ALLOWED_SOURCES })] };
    const seen = new Set();
    for (const e of entries) {
      const problem = sourceProblem(e.text);
      if (problem) return { error: ['allowed_sources', t(problem === 'prefix' ? 'keys.limits.errSourcesPrefix' : 'keys.limits.errSourcesLine', { n: e.line })] };
      const norm = e.text.toLowerCase();
      if (seen.has(norm)) return { error: ['allowed_sources', t('keys.limits.errSourcesDup', { n: e.line })] };
      seen.add(norm);
    }
    const values = { allowed_sources: entries.map((e) => e.text) };
    for (const l of NUMBER_LIMITS) {
      const n = limitNumber(slots[l.name].control.value, l.max);
      if (Number.isNaN(n)) return { error: [l.name, t('keys.limits.errRange', { max: fmt.int(l.max) })] };
      values[l.name] = n;
    }
    return { values };
  };
  const body = (values) => {
    const out = {};
    if (!cur) {
      if (values.allowed_sources.length) out.allowed_sources = values.allowed_sources;
      for (const l of NUMBER_LIMITS) if (values[l.name] != null) out[l.name] = values[l.name];
      return out;
    }
    if (!sameJson(values.allowed_sources, cur.allowed_sources || [])) out.allowed_sources = values.allowed_sources.length ? values.allowed_sources : null;
    for (const l of NUMBER_LIMITS) if (values[l.name] !== (cur[l.name] ?? null)) out[l.name] = values[l.name];
    return out;
  };
  const showError = (name, msg) => {
    const s = slots[name];
    s.err.textContent = msg;
    s.err.hidden = false;
    s.control.setAttribute('aria-invalid', 'true');
    s.control.setAttribute('aria-describedby', `${s.id}-help ${s.id}-err`);
    s.control.focus();
    s.err.scrollIntoView({ block: 'nearest' });
  };
  const clearErrors = () => {
    for (const s of Object.values(slots)) {
      s.err.textContent = '';
      s.err.hidden = true;
      s.control.removeAttribute('aria-invalid');
      s.control.setAttribute('aria-describedby', `${s.id}-help`);
    }
  };
  // The server's refusal of one of the limits, worded in the console's language next to its
  // field. Returns false for any other error.
  const serverError = (err) => {
    if (!(err instanceof ApiError) || err.code !== 'invalid_request' || !LIMIT_NAMES.includes(err.field)) return false;
    if (err.field === 'allowed_sources') {
      const m = /\bentry (\d+)\b/.exec(err.message || '');
      const line = m ? lines[Number(m[1]) - 1] : undefined;
      let msg = t('keys.limits.errSources');
      if (err.reason === 'too_many') msg = t('keys.limits.errSourcesMany', { max: MAX_ALLOWED_SOURCES });
      else if (line && err.reason === 'duplicate') msg = t('keys.limits.errSourcesDup', { n: line });
      else if (line && err.reason === 'bad_range') msg = t(/prefix longer/.test(err.message) ? 'keys.limits.errSourcesPrefix' : 'keys.limits.errSourcesLine', { n: line });
      showError('allowed_sources', msg);
    } else {
      const l = NUMBER_LIMITS.find((x) => x.name === err.field);
      showError(l.name, t('keys.limits.errRange', { max: fmt.int(l.max) }));
    }
    return true;
  };
  return { node, read, body, showError, clearErrors, serverError };
}

// ---------------------------------------------------------------- key dialogs

// Creates a key, edits one, or, given a key `request` from a computer, approves that request
// with the key the form describes: the key's secret then goes to the computer only.
function openKeyForm(key, { routeOnly = false, request = null } = {}) {
  const creating = !key;
  const title = request ? t('enr.form.title', { name: request.name }) : creating ? t('keys.form.createTitle') : routeOnly ? t('keys.form.routeTitle', { name: key.name }) : t('keys.form.editTitle', { name: key.name });
  const d = dialog({ title });
  const owners = [...new Set((state.data.keys || []).map((k) => k.owner).filter(Boolean))];
  const nameIn = h('input', { id: 'key-name', type: 'text', value: key?.name ?? request?.name ?? '', placeholder: t('keys.form.namePh'), autocomplete: 'off', maxlength: '64', required: true });
  const ownerIn = h('input', { id: 'key-owner', type: 'text', value: key?.owner ?? '', placeholder: t('keys.form.ownerPh'), autocomplete: 'off', list: 'owners-list', maxlength: '64', 'aria-describedby': 'key-owner-help' });
  const paidIn = h('input', { id: 'key-paid', type: 'checkbox', checked: !!key?.allow_paid, 'aria-describedby': 'key-paid-help' });
  const capCurrent = key?.paid_daily_cap_usd ?? null;
  const capIn = h('input', { id: 'key-cap', type: 'text', inputmode: 'decimal', autocomplete: 'off', class: 'input-num', 'aria-describedby': 'key-cap-help', value: capCurrent == null ? '' : String(capCurrent) });
  const route = routeEditor(key?.route ?? ['default'], 'key-route');
  const formId = `form-${++dialogSeq}`;
  const submit = h('button', { type: 'submit', form: formId, class: 'btn btn-primary' }, h('span', request ? t('enr.form.submit') : creating ? t('keys.form.submitCreate') : t('common.save')));
  const checkId = `${formId}-check`;
  const twins = request ? twinsOf(request) : 0;
  const codeCheck = request
    ? h(
        'div',
        { class: twins ? 'note note-warn enr-check' : 'note enr-check', id: checkId },
        icon(twins ? 'alert' : 'info', 16),
        h(
          'div',
          twins ? h('p', { class: 'strong' }, tn('enr.form.twins', twins)) : null,
          h('p', t('enr.form.check')),
          h('p', { class: 'enr-code enr-code-lg' }, request.code),
          request.remote ? h('p', { class: 'muted small' }, t('enr.form.from', { addr: request.remote })) : null,
        ),
      )
    : null;
  if (codeCheck) d.el.setAttribute('aria-describedby', checkId);
  const cancel = btn(t('common.cancel'));
  cancel.addEventListener('click', () => d.close());
  const paidFields = routeOnly
    ? null
    : h(
        'fieldset',
        { class: 'field paid-fields' },
        h('legend', { class: 'sr-only' }, t('keys.form.paid')),
        h('label', { class: 'check', for: 'key-paid' }, paidIn, h('span', { class: 'field-label' }, t('keys.form.paid'))),
        h('p', { class: 'field-help', id: 'key-paid-help' }, t('keys.form.paidHelp')),
        h(
          'div',
          { class: 'field' },
          h('label', { for: 'key-cap', class: 'field-label' }, t('keys.form.paidCap')),
          h('div', { class: 'inline-add' }, capIn, h('span', { class: 'muted' }, t('keys.form.paidCapUnit'))),
          h('p', { class: 'field-help', id: 'key-cap-help' }, t('keys.form.paidCapHelp')),
        ),
      );
  const limits = routeOnly ? null : limitsGroup(key);
  const form = h(
    'form',
    { class: 'form', id: formId, novalidate: true },
    codeCheck,
    routeOnly ? null : field(t('keys.form.name'), nameIn, null, 'key-name'),
    routeOnly ? null : field(t('keys.form.owner'), ownerIn, t('keys.form.ownerHelp'), 'key-owner'),
    routeOnly ? null : h('datalist', { id: 'owners-list' }, owners.map((o) => h('option', { value: o }))),
    h('fieldset', { class: 'field' }, h('legend', { class: 'field-label' }, t('keys.form.route')), h('p', { class: 'field-help' }, t('keys.form.routeHelp')), route.node),
    paidFields,
    limits?.node,
  );
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    d.error(null);
    limits?.clearErrors();
    const r = route.value();
    if (!r.length) return d.error(t('keys.form.routeEmpty'));
    const typed = limits?.read();
    if (typed?.error) return limits.showError(...typed.error);
    // The key's own paid cap: empty means none.
    let capMicros = null;
    if (!routeOnly && capIn.value.trim()) {
      capMicros = usdToMicros(capIn.value);
      if (capMicros == null || capMicros <= 0) {
        capIn.focus();
        return d.error(t('err.keyCap'));
      }
    }
    try {
      if (creating) {
        const name = nameIn.value.trim();
        if (!name) {
          nameIn.focus();
          return d.error(t('keys.form.nameRequired'));
        }
        const owner = ownerIn.value.trim();
        const body = { name, owner: owner || null, route: r, allow_paid: paidIn.checked, ...limits.body(typed.values) };
        if (capMicros != null) body.paid_daily_cap_usd = capMicros / 1e6;
        if (request) {
          const res = await busy(submit, 'common.saving', () => requestAction(request.id, 'approve', body));
          d.close();
          toast(t('enr.approvedToast', { name: res.name }));
          refreshRequests();
          return;
        }
        const res = await busy(submit, 'common.saving', () => post('/api/keys', body));
        d.close();
        refresh();
        openSecretDialog(res, false);
      } else {
        const body = { route: r };
        if (!routeOnly) {
          const name = nameIn.value.trim();
          if (!name) {
            nameIn.focus();
            return d.error(t('keys.form.nameRequired'));
          }
          body.name = name;
          body.owner = ownerIn.value.trim();
          if (paidIn.checked !== !!key.allow_paid) body.allow_paid = paidIn.checked;
          // Absent leaves the cap, null clears it, a number sets it.
          const before = capCurrent == null ? null : usdToMicros(String(capCurrent));
          if (capMicros !== before) body.paid_daily_cap_usd = capMicros == null ? null : capMicros / 1e6;
          Object.assign(body, limits.body(typed.values));
        }
        const res = await busy(submit, 'common.saving', () => patch(`/api/keys/${encodeURIComponent(key.id)}`, body));
        d.close();
        toast(t('keys.saved', { name: res.name }));
        refresh();
      }
    } catch (err) {
      if (limits?.serverError(err)) return;
      d.error(serverMessage(err));
      // The request expired or was handled elsewhere: approving again would fail the same way.
      if (err instanceof RequestGone) submit.disabled = true;
    }
  });
  d.setBody(form);
  d.setFoot(cancel, submit);
  d.focusFirst();
}

// A key request that is no longer waiting: expired, or approved or refused elsewhere.
class RequestGone extends Error {}

// Approves or refuses a key request. A 404 or 409 refreshes the list and rejects with a
// RequestGone whose message explains it in the console's language.
async function requestAction(id, verb, body) {
  try {
    return await post(`/api/enrollments/${encodeURIComponent(id)}/${verb}`, body);
  } catch (e) {
    if (e instanceof ApiError && (e.status === 404 || e.status === 409)) {
      refresh();
      throw new RequestGone(t(e.status === 409 ? 'enr.already' : 'enr.gone'));
    }
    throw e;
  }
}

// Refreshes after an approval or a refusal. The button that opened the dialog goes away with
// its request's buttons, so focus moves to the page title instead of falling to the body.
async function refreshRequests() {
  await refresh();
  const a = document.activeElement;
  if (!a || a === document.body || !a.isConnected) document.getElementById('page-title')?.focus({ preventScroll: true });
}

// The Codex CLI provider block declaring poolgate, for a server that does not send its own.
function codexConfigFor(codexBase) {
  return `model_provider = "poolgate"\n\n[model_providers.poolgate]\nname = "poolgate"\nbase_url = "${codexBase}"\nwire_api = "responses"\nsupports_websockets = false\n`;
}

// The secret exists only in this dialog's nodes; closing removes them from the page.
function openSecretDialog(res, rotated) {
  const name = res.key.name;
  const d = dialog({ title: rotated ? t('secret.titleRotated', { name }) : t('secret.titleCreated', { name }), wide: true });
  const base = res.base_url;
  const codexBase = res.codex_base_url || `${base}/backend-api/codex`;
  const codexConfig = (res.codex_config || codexConfigFor(codexBase)).replace(/\n+$/, '');
  const setup = `poolgate setup --url "${base}"`;
  const ps = `$env:ANTHROPIC_BASE_URL = "${base}"`;
  const sh = `export ANTHROPIC_BASE_URL='${base}'`;
  const done = btn(t('secret.done'), { variant: 'primary' });
  done.addEventListener('click', () => d.close());
  const block = (title, helpText, ...body) => h('section', { class: 'secret-block' }, h('h3', { class: 'sub-title' }, title), helpText ? h('p', { class: 'small muted' }, helpText) : null, ...body);
  // The device URL holds the secret: only its origin may appear in a message.
  const clear = publicHttpOrigin(base);
  d.setBody(
    h('p', { class: 'note note-warn' }, icon('alert', 16), h('span', t('secret.once'))),
    clear ? h('p', { class: 'note note-warn' }, icon('alert', 16), h('span', t('keys.plainHttp', { url: clear }))) : null,
    block(t('secret.setup'), t('secret.setupHelp'), copyBlock(t('secret.setupCmd'), setup), h('p', { class: 'small muted' }, t('secret.addresses'))),
    block(t('secret.manual'), t('secret.manualHelp'), h('div', { class: 'two-col' }, copyBlock(t('secret.ps'), ps), copyBlock(t('secret.posix'), sh)), h('p', { class: 'note' }, icon('info', 16), h('span', t('secret.login')))),
    block(
      t('secret.codex'),
      t('secret.codexHelp'),
      copyBlock(t('secret.codexSnippet'), codexConfig, { multiline: true }),
    ),
  );
  d.setFoot(done);
  d.el.querySelector('.copy-row .btn')?.focus();
}

// ---------------------------------------------------------------- actions

// The server writes its messages in English for logs and scripts; the console words the ones
// it recognises in its own language and otherwise quotes the server as is.
const FIELD_ERRORS = {
  public_url: 'set.publicUrlBad',
  session_ttl_secs: 'set.ttlBad',
  switch_threshold: 'err.threshold',
  quota_probe_secs: 'set.probeBad',
  ledger_retention_days: 'set.retentionBad',
  pools: 'pools.invalid',
  route: 'keys.form.routeInvalid',
  name: 'err.name',
  owner: 'err.owner',
  daily_cap_usd: 'err.apiCap',
  paid_daily_cap_usd: 'err.keyCap',
  upstream_base: 'err.apiBase',
  models: 'err.apiModels',
  direct_models: 'err.apiModels',
  model_map: 'err.apiMapBad',
  strip_request_fields: 'err.apiStripBad',
  prices: 'err.apiPricesBad',
  api_key: 'err.apiKeyBad',
};

// Reasons that say the same thing whichever field they come with.
const REASON_ERRORS = {
  invalid_api_key: 'err.invalidApiKey',
  not_api_key: 'err.notApiKey',
  unsupported_kind: 'err.unsupportedKind',
  probe_unsupported: 'err.probeUnsupported',
  state_required: 'err.loginStateRequired',
  fixed_redirect_port: 'err.loginFixedPort',
  wrong_provider: 'err.wrongProvider',
  forbidden_address: 'err.apiBaseAddress',
  turned_off: 'win.off',
  not_unix_ms: 'export.badDate',
  before_from: 'export.toBeforeFrom',
  not_a_cursor: 'ledger.badCursor',
};

// ---------------------------------------------------------------- lockout

// Seconds left before the server takes calls from this address again.
const lockLeft = () => Math.max(0, Math.ceil((state.lockedUntil - Date.now()) / 1000));

// The server's answer to an address that sent too many wrong tokens.
const isLockout = (err) => err instanceof ApiError && err.status === 429 && err.code === 'rate_limited';

// What to say while the address is locked out, with the time it ends; once it has ended, that
// the owner can try again.
function lockMessage() {
  return lockLeft() > 0 ? t('err.locked', { time: fmt.time(state.lockedUntil) }) : t('err.lockOver');
}

// Notes a lockout answer: no admin call is sent until its Retry-After has passed, and at its
// end the screen is redrawn, and refreshed when signed in.
let lockTimer = null;
setLockoutHandler((err) => {
  if (!isLockout(err)) return;
  const until = Date.now() + (err.retryAfter ?? 60) * 1000;
  state.lockedUntil = Math.max(state.lockedUntil, until);
  clearTimeout(lockTimer);
  lockTimer = setTimeout(
    () => {
      lockTimer = null;
      render();
      if (state.authed) refresh();
    },
    state.lockedUntil - Date.now() + 250,
  );
  render();
});

function serverMessage(err, { login = false } = {}) {
  if (err instanceof ApiError && err.code === 'network') return t('common.networkError');
  if (!(err instanceof ApiError)) return err.message;
  const msg = err.message || '';
  if (isLockout(err)) return lockMessage();
  // Refusals for load (429) and unavailability (503) are quoted as the server words them.
  if (err.status === 429 || err.status === 503) return msg;
  if (err.code === 'port_in_use') return t('err.loginPortInUse');
  if (err.reason && REASON_ERRORS[err.reason]) return t(REASON_ERRORS[err.reason]);
  if (login) {
    if (err.code === 'sign_in_refused') return err.detail ? t('err.loginDenied', { line: err.detail }) : t('err.loginDeniedPlain');
    if (err.code === 'cancelled') return t('err.loginCancelled');
    if (err.code === 'not_found' && err.field === 'account_id') return t('err.gone');
    if (err.code === 'invalid_grant') return t('err.loginRefused');
    if (err.code === 'account_mismatch') return t('err.loginMismatch');
    if (err.code === 'not_found') return t('err.loginExpired');
    if (err.code === 'upstream_error') return t('err.loginUpstream');
    if (err.code === 'invalid_request' && err.field === 'code') {
      if (err.reason === 'is_authorize_link') return t('err.loginAuthorizeLink');
      return err.reason === 'state_mismatch' ? t('err.loginState') : t('err.loginCode');
    }
  }
  if (err.code === 'invalid_request') {
    const field = err.field;
    if (field && FIELD_ERRORS[field]) return t(FIELD_ERRORS[field]);
  }
  if (err.code === 'not_found') return t('err.gone');
  if (login) return t('err.loginFailed', { msg });
  if (err.code === 'conflict') return t('err.conflict', { msg });
  return t('err.server', { msg });
}

async function rowAction(id, fn) {
  delete state.ui.rowErrors[id];
  try {
    await fn();
    await refresh();
  } catch (e) {
    if (e instanceof ApiError && e.status === 401) return;
    state.ui.rowErrors[id] = () => serverMessage(e);
    render();
  }
}

// Reads every account's quotas from the upstream now and says what came back. A refusal is
// the upstream's answer, reported with its HTTP status, not a poolgate failure.
async function probeAll() {
  if (state.ui.probeBusy) return;
  // The record each account had before; comparing with it needs no agreement between clocks.
  const previous = new Map(accountsList().map((a) => [a.id, a.last_probe?.at ?? null]));
  state.ui.probeBusy = true;
  state.ui.probeResult = null;
  render();
  try {
    const views = await post('/api/accounts/probe');
    const list = Array.isArray(views) ? views : [];
    if (state.data.accounts && list.length) {
      const fresh = new Map(list.map((v) => [v.id, v]));
      state.data.accounts = state.data.accounts.map((a) => fresh.get(a.id) || a);
    }
    // Only probes of this run count; an account that was not probed keeps its older record.
    const probed = list.filter((v) => v.last_probe && v.last_probe.at !== previous.get(v.id));
    const refused = probed.filter((v) => v.last_probe.outcome === 'refused');
    const failed = probed.filter((v) => v.last_probe.outcome === 'failed');
    const ok = probed.length - refused.length - failed.length;
    const lines = () => [
      !probed.length ? t('acc.probe.done.none') : ok > 0 ? tn('acc.probe.done', ok) : null,
      refused.length ? t('acc.probe.refusedSome', { names: refused.map((v) => (v.last_probe.http_status ? t('acc.probe.nameStatus', { name: v.name, status: v.last_probe.http_status }) : v.name)).join(', ') }) : null,
      failed.length ? t('acc.probe.failedSome', { names: failed.map((v) => (v.last_probe.message ? t('acc.probe.nameMsg', { name: v.name, msg: v.last_probe.message }) : v.name)).join(', ') }) : null,
    ].filter(Boolean);
    state.ui.probeResult = { kind: refused.length || failed.length ? 'warn' : 'ok', lines };
  } catch (e) {
    if (e instanceof ApiError && e.status === 401) return;
    state.ui.probeResult = { kind: 'warn', lines: () => [serverMessage(e)] };
  } finally {
    state.ui.probeBusy = false;
    render();
  }
  refresh();
}

const findAccount = (id) => accountsList().find((a) => a.id === id);
const findKey = (id) => (state.data.keys || []).find((k) => k.id === id);
// Key requests from computers, waiting or approved and not yet collected, oldest first.
const keyRequests = () => (Array.isArray(state.data.enrollments) ? state.data.enrollments : []);
const findRequest = (id) => keyRequests().find((r) => r.id === id);
// How many other waiting requests carry the name of `r`, letter case aside. Any machine that
// reaches the server can file one under a guessed name: then only the code tells them apart.
const twinsOf = (r) => {
  const name = r.name.toLowerCase();
  return keyRequests().filter((o) => o.id !== r.id && o.state === 'pending' && o.name.toLowerCase() === name).length;
};

const ACTIONS = {
  skip: () => document.getElementById('main')?.focus(),
  logout: () => logout(),
  'toggle-theme': () => {
    const dark = effectiveTheme() === 'dark';
    setTheme(dark ? 'light' : 'dark');
  },
  'acc-add': () => openAddDialog(),
  'acc-probe-all': () => probeAll(),
  'probe-dismiss': () => {
    state.ui.probeResult = null;
    render();
    document.getElementById('page-title')?.focus({ preventScroll: true });
  },
  'acc-relogin': (id) => {
    const a = findAccount(id);
    if (a) openLoginDialog(a);
  },
  'acc-edit': (id) => {
    const a = findAccount(id);
    if (a) openAccountEdit(a);
  },
  'acc-pools': (id) => {
    const a = findAccount(id);
    if (a) openAccountEdit(a, { poolsOnly: true });
  },
  'acc-toggle': (id) => {
    const a = findAccount(id);
    if (!a) return;
    rowAction(id, async () => {
      await patch(`/api/accounts/${encodeURIComponent(id)}`, { enabled: !a.enabled });
      toast(t(a.enabled ? 'acc.disabledToast' : 'acc.enabledToast', { name: a.name }));
    });
  },
  'acc-delete': (id) => {
    const a = findAccount(id);
    if (!a)
      return;
    confirmDialog({
      title: t('acc.delete.title', { name: a.name }),
      body: t('acc.delete.body'),
      confirmLabel: t('acc.delete.confirm'),
      onConfirm: async () => {
        await del(`/api/accounts/${encodeURIComponent(id)}`);
        toast(t('acc.deleted', { name: a.name }));
        refresh();
      },
    });
  },
  'key-create': () => openKeyForm(null),
  'key-edit': (id) => {
    const k = findKey(id);
    if (k) openKeyForm(k);
  },
  'key-route': (id) => {
    const k = findKey(id);
    if (k) openKeyForm(k, { routeOnly: true });
  },
  'key-toggle': (id) => {
    const k = findKey(id);
    if (!k) return;
    rowAction(id, async () => {
      await patch(`/api/keys/${encodeURIComponent(id)}`, { enabled: !k.enabled });
      toast(t(k.enabled ? 'keys.disabledToast' : 'keys.enabledToast', { name: k.name }));
    });
  },
  'key-rotate': (id) => {
    const k = findKey(id);
    if (!k) return;
    confirmDialog({
      title: t('keys.rotate.title', { name: k.name }),
      body: t('keys.rotate.body'),
      confirmLabel: t('keys.rotate.confirm'),
      onConfirm: () => post(`/api/keys/${encodeURIComponent(id)}/rotate`),
      after: (res) => {
        refresh();
        openSecretDialog(res, true);
      },
    });
  },
  'key-delete': (id) => {
    const k = findKey(id);
    if (!k) return;
    confirmDialog({
      title: t('keys.delete.title', { name: k.name }),
      body: t('keys.delete.body'),
      confirmLabel: t('keys.delete.confirm'),
      onConfirm: async () => {
        await del(`/api/keys/${encodeURIComponent(id)}`);
        toast(t('keys.deleted', { name: k.name }));
        refresh();
      },
    });
  },
  'req-approve': (id) => {
    const r = findRequest(id);
    if (r) openKeyForm(null, { request: r });
  },
  'req-deny': (id) => {
    const r = findRequest(id);
    if (!r) return;
    confirmDialog({
      title: t('enr.deny.title', { name: r.name }),
      body: t('enr.deny.body'),
      confirmLabel: t('enr.deny.confirm'),
      onConfirm: async () => {
        await requestAction(id, 'deny');
        toast(t('enr.deniedToast', { name: r.name }));
        refreshRequests();
      },
    });
  },
  'win-open': async () => {
    const b = document.querySelector('[data-action="win-open"]');
    try {
      const w = await (b ? busy(b, null, openKeyWindow) : openKeyWindow());
      toast(tn('win.openedToast', Math.round(w.seconds_left / 60)));
    } catch (err) {
      if (err.status !== 401) toast(serverMessage(err));
    }
  },
  'win-close': async () => {
    try {
      state.data.keyWindow = { ...(await del('/api/enrollments/window')), received: Date.now() };
      toast(t('win.closedToast'));
      render();
      requestAnimationFrame(() => document.querySelector('[data-action="win-open"]')?.focus());
    } catch (err) {
      if (err.status !== 401) toast(serverMessage(err));
    }
  },
  'ledger-older': () => loadOlder(),
  'ledger-latest': () => showLedgerBefore(null),
  'ledger-export': () => openExportDialog(),
  'set-url-suggest': () => {
    const v = publicUrlSuggestion(state.data.settings?.public_url);
    if (!v) return;
    draftSettings().public_url = v;
    state.ui.settingsError = null;
    render();
    requestAnimationFrame(() => document.getElementById('set-url')?.focus());
  },
  sort: (col) => {
    const u = state.ui.usage;
    if (u.sort === col) u.dir = -u.dir;
    else {
      u.sort = col;
      u.dir = col === 'label' ? 1 : -1;
    }
    render();
  },
  'set-reset': () => {
    state.ui.settingsDraft = null;
    state.ui.settingsError = null;
    render();
  },
};

const CHANGES = {
  'ov-requests': (v) => {
    state.ui.ovRequests = v;
    render();
  },
  'ov-metric': (v) => {
    state.ui.ovMetric = v;
    delete state.data.ovSeries;
    refresh();
  },
  'usage-window': (v) => {
    state.ui.usage.window = v;
    refresh();
  },
  'usage-group': (v) => {
    state.ui.usage.group_by = v;
    delete state.data.summary;
    delete state.data.series;
    refresh();
  },
  'usage-metric': (v) => {
    state.ui.usage.metric = v;
    refresh();
  },
  'ledger-filter': (v) => {
    state.ui.ledger.filter = v;
    render();
  },
  'win-minutes': (v) => {
    const m = Number(v);
    if (WINDOW_MINUTES.includes(m)) state.ui.winMinutes = m;
    render();
  },
  theme: (v) => setTheme(v === 'system' ? null : v),
  lang: (v) => switchLanguage(v),
};

// Redraws the page in another language. The session, the screen and the drafts stay; a
// `?lang=` in the address is dropped so that it does not override the new choice on reload.
function switchLanguage(code) {
  if (code === language() || !setLanguage(code)) return;
  try {
    const u = new URL(location.href);
    if (u.searchParams.has('lang')) {
      u.searchParams.delete('lang');
      history.replaceState(history.state, '', u);
    }
  } catch {
    // The address keeps its parameter; the stored choice still applies.
  }
  hideTooltip();
  render();
}

const TTL_MIN = 60;
const TTL_MAX = 7 * 86400;
const TTL_UNITS = { min: 60, h: 3600 };

// How a session lifetime reads best: whole hours in hours, anything else in minutes.
function ttlView(secs) {
  return secs % 3600 === 0 ? { unit: 'h', text: String(secs / 3600) } : { unit: 'min', text: String(Math.round(secs / 60)) };
}

function ttlSecs(text, unit) {
  const v = Number(String(text).trim().replace(',', '.'));
  if (!String(text).trim() || !Number.isFinite(v)) return null;
  return Math.round(v * TTL_UNITS[unit]);
}

const DISTRIBUTIONS = ['off', 'even', 'round_robin', 'adaptive'];
// The rules of the adaptive distribution, in the order "How Adaptive decides" lists them.
const ADAPTIVE_RULES = ['pressure', 'level', 'margin', 'discover', 'move', 'idle', 'inUse'];
// When computers may ask for a key, as the server's `key_requests` setting names it.
const KEY_REQUEST_MODES = ['window', 'always', 'off'];
// Offered intervals for the quota probe, in seconds; 0 turns it off.
const PROBE_CHOICES = [0, 300, 900, 1800, 3600, 6 * 3600, 86400];
const PROBE_MIN = 60;
const PROBE_MAX = 86400;
const RETENTION_MAX = 3650;

// The settings as the form edits them. A field the server did not send stays absent.
function settingsForm(cur) {
  const tv = ttlView(cur.session_ttl_secs);
  const f = { ...cur, ttl_text: tv.text, ttl_unit: tv.unit };
  if (cur.ledger_retention_days != null) f.retention_text = String(cur.ledger_retention_days);
  return f;
}

function draftSettings() {
  if (!state.ui.settingsDraft) state.ui.settingsDraft = settingsForm(state.data.settings);
  return state.ui.settingsDraft;
}

function probeLabel(secs) {
  if (secs === 0) return t('set.probe.off');
  if (secs === 60) return t('set.probe.minutely');
  if (secs === 3600) return t('set.probe.hourly');
  return t('set.probe.every', { d: fmt.span(secs) });
}

function retentionDays(text) {
  const v = String(text).trim();
  return /^\d+$/.test(v) ? Number(v) : null;
}

// Mirrors the server's rules so the message can be given in the console's language before
// sending.
function publicUrlProblem(raw) {
  const v = raw.trim();
  let u;
  try {
    u = new URL(v);
  } catch {
    return t('set.publicUrlBad');
  }
  if (u.protocol !== 'http:' && u.protocol !== 'https:') return t('set.publicUrlBad');
  if (!u.hostname) return t('set.publicUrlBad');
  if (u.username || u.password) return t('set.publicUrlCreds');
  if (u.search || u.hash || /[?#]/.test(v)) return t('set.publicUrlQuery');
  if (v.endsWith('/')) return t('set.publicUrlSlash');
  return null;
}

// The PATCH body for the draft, or an error message; an empty body means nothing changed.
function settingsChanges() {
  const d = state.ui.settingsDraft;
  const cur = state.data.settings;
  if (!d || !cur) return { body: {} };
  const body = {};
  if (d.switch_threshold !== cur.switch_threshold) body.switch_threshold = d.switch_threshold;
  if (d.distribute_sessions !== cur.distribute_sessions) body.distribute_sessions = d.distribute_sessions;
  if (d.public_url.trim() !== cur.public_url) body.public_url = d.public_url.trim();
  const ttl = ttlSecs(d.ttl_text, d.ttl_unit);
  if (ttl !== cur.session_ttl_secs) body.session_ttl_secs = ttl;
  if (cur.quota_probe_secs != null && d.quota_probe_secs !== cur.quota_probe_secs) body.quota_probe_secs = d.quota_probe_secs;
  const keep = cur.ledger_retention_days != null ? retentionDays(d.retention_text) : undefined;
  if (cur.ledger_retention_days != null && keep !== cur.ledger_retention_days) body.ledger_retention_days = keep;
  if (typeof cur.key_requests === 'string' && d.key_requests !== cur.key_requests) body.key_requests = d.key_requests;
  let error = null;
  if ('public_url' in body) error = publicUrlProblem(d.public_url);
  if (!error && 'session_ttl_secs' in body && (ttl == null || ttl < TTL_MIN || ttl > TTL_MAX)) error = t('set.ttlBad');
  if (!error && 'quota_probe_secs' in body && body.quota_probe_secs !== 0 && !(body.quota_probe_secs >= PROBE_MIN && body.quota_probe_secs <= PROBE_MAX)) error = t('set.probeBad');
  if (!error && 'ledger_retention_days' in body && (keep == null || keep > RETENTION_MAX)) error = t('set.retentionBad');
  return { body, error };
}

// ---------------------------------------------------------------- theme

function effectiveTheme() {
  const a = document.documentElement.getAttribute('data-theme');
  if (a) return a;
  return matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
}

function storedTheme() {
  try {
    return localStorage.getItem('poolgate.theme') || 'system';
  } catch {
    return 'system';
  }
}

function setTheme(v) {
  try {
    if (v) localStorage.setItem('poolgate.theme', v);
    else localStorage.removeItem('poolgate.theme');
  } catch {
    // Not remembered, still applied.
  }
  if (v) document.documentElement.setAttribute('data-theme', v);
  else document.documentElement.removeAttribute('data-theme');
  render();
}

matchMedia('(prefers-color-scheme: dark)').addEventListener('change', () => render());

// ---------------------------------------------------------------- screens

function figure(label, value, sub, attrs = {}) {
  return h('div', { class: 'figure', ...attrs }, h('div', { class: 'figure-label' }, label), h('div', { class: 'figure-value' }, value), h('div', { class: 'figure-sub' }, sub || ' '));
}

function accountCard(a, now) {
  return h(
    'article',
    { class: ['acc-card', `acc-${a.state}`], 'data-key': a.id },
    h(
      'header',
      { class: 'acc-card-head' },
      h('div', { class: 'acc-id' }, h('h3', { class: 'acc-name' }, h('span', { class: 'truncate', title: a.name }, a.name), providerBadge(a)), h('p', { class: 'muted truncate', title: accountSubline(a) }, accountSubline(a))),
      stateBadge(a, now, { compact: true }),
    ),
    a.state === 'exhausted' && a.state_until ? h('p', { class: 'acc-until' }, t('state.until', { when: fmt.until(a.state_until, now) })) : null,
    chips(a.pools),
    accountMeters(a, now),
    refusalNote(a, now),
    deniedNote(a, now),
    a.state === 'needs_login' ? h('div', { class: 'acc-card-foot' }, reviveButton(a)) : null,
  );
}

function measuredWidth(name, fallback) {
  return state.chartWidth[name] || fallback;
}

// A group's display name: the server's label, or the provider's name when grouping by it.
function providerName(p) {
  return has(`provider.${p}`) ? t(`provider.${p}`) : p;
}

function chartBlock(name, series, dimension, metric) {
  const w = measuredWidth(name, 720);
  if (series && dimension === 'provider') series = { ...series, groups: series.groups.map((g) => ({ ...g, label: providerName(g.group) })) };
  return h('div', { class: 'chart-host', 'data-chart-host': name }, series ? stackedColumns({ series, dimension, width: w, metric, emptyLabel: dimension === 'owner' ? t('usage.noOwner') : t('usage.noValue') }) : h('div', { class: 'chart-placeholder' }));
}

// A failed request that reached no account: poolgate answered it itself (too many requests in
// flight for the key, no room for its body, no account left, ...).
const refusedByPoolgate = (r) => r.status >= 400 && !r.account_id && !r.attempts;

// The reasons poolgate gives when a key's own limits refuse a request, as the ledger stores
// them, worded in the console's language; any other reason is quoted as the server words it.
const KEY_REFUSALS = [
  [/^this device key is not accepted from this address$/, () => t('req.refusal.sources')],
  [/^this device key is limited to (\d+) requests per minute$/, (m) => t('req.refusal.perMinute', { n: fmt.int(Number(m[1])) })],
  [/^this device key has used its (\d+) tokens for today; the count starts again at 00:00 UTC$/, (m) => t('req.refusal.perDay', { n: fmt.int(Number(m[1])) })],
  [/^too many requests in flight for this key$/, () => t('req.refusal.inFlight')],
];

function refusalReason(error) {
  for (const [re, word] of KEY_REFUSALS) {
    const m = re.exec(error);
    if (m) return word(m);
  }
  return error;
}

function statusCell(r) {
  const cls = r.status < 400 ? 'ok' : r.status === 429 ? 'warn' : 'err';
  const ic = cls === 'ok' ? 'check' : cls === 'warn' ? 'pause' : 'alert';
  const refused = refusedByPoolgate(r);
  const word = cls === 'ok' ? t('req.status.ok') : refused ? t('req.status.refused') : cls === 'warn' ? t('req.status.limited') : t('req.status.error');
  const error = r.error && refused ? refusalReason(r.error) : r.error;
  return h('span', { class: ['status', `status-${cls}`], title: error ? t('req.status.title', { word, error }) : word }, icon(ic, 14), h('span', { class: 'num' }, String(r.status)), h('span', { class: 'sr-only' }, word));
}

function cacheCell(r) {
  const cs = requestCacheState(r);
  return h(
    'span',
    { class: 'cache-cell' },
    cs === 'none' ? h('span', { class: 'muted' }, t('common.none')) : h('span', { class: ['badge', 'cache-badge', `cache-${cs}`], title: t(`cache.${cs}.help`) }, t(`cache.${cs}`)),
    r.switched ? h('span', { class: 'switched-mark', title: t('req.switched') }, icon('rotate', 14), h('span', { class: 'sr-only' }, t('req.switched'))) : null,
  );
}

// The cost cell of a request: a paid badge on a paid row, its cost or "unknown cost".
function costCell(r) {
  const known = r.cost_usd != null;
  const source = r.cost_source && has(`req.costSource.${r.cost_source}`) ? t(`req.costSource.${r.cost_source}`) : null;
  return h(
    'span',
    { class: 'cost-cell' },
    r.paid ? h('span', { class: ['badge', 'paid-badge'], title: t('req.paidTitle') }, t('req.paid')) : null,
    known ? h('span', { class: 'num', title: source }, fmt.usd(r.cost_usd)) : r.paid ? h('span', { class: 'muted small' }, t('req.costUnknown')) : h('span', { class: 'muted' }, t('common.none')),
  );
}

// The time of a ledger row: the clock time alone today, with the day before that.
function rowTime(ms, dated) {
  const time = fmt.time(ms);
  if (!dated || new Date(ms).toDateString() === new Date().toDateString()) return time;
  return t('req.dayTime', { day: fmt.day(ms), time });
}

function requestsTable(rows, { dated = false, empty = t('ov.latest.empty') } = {}) {
  if (!rows.length) return h('p', { class: 'empty-inline' }, empty);
  return h(
    'div',
    { class: 'table-wrap' },
    h(
      'table',
      { class: 'table table-compact' },
      h('thead', h('tr', h('th', t('req.col.time')), h('th', t('req.col.key')), h('th', t('req.col.account')), h('th', t('req.col.model')), h('th', { class: 'r' }, t('req.col.tokens')), h('th', t('req.col.cache')), h('th', t('req.col.cost')), h('th', t('req.col.status')), h('th', { class: 'r' }, t('req.col.duration')))),
      h(
        'tbody',
        rows.map((r) =>
          h(
            'tr',
            { 'data-key': String(r.id) },
            h('td', { class: 'num nowrap', title: fmt.full(r.ts_ms) }, rowTime(r.ts_ms, dated)),
            h('td', h('span', { class: 'truncate cell-name', title: r.key_name }, r.key_name)),
            h('td', h('span', { class: 'truncate cell-name', title: r.account_name || '' }, r.account_name || t('common.none'))),
            h('td', h('span', { class: 'model-cell' }, h('span', { class: 'truncate cell-model', title: r.model || '' }, r.model || t('common.none')), r.provider === 'codex' ? h('span', { class: ['badge', 'prov-badge', 'prov-codex'] }, t('provider.codex')) : null)),
            h('td', { class: 'r num' }, fmt.int(usageTotal(r.usage))),
            h('td', { class: 'nowrap' }, cacheCell(r)),
            h('td', { class: 'nowrap' }, costCell(r)),
            h('td', statusCell(r)),
            h('td', { class: 'r num nowrap' }, fmt.duration(r.duration_ms)),
          ),
        ),
      ),
    ),
  );
}

function screenOverview(now) {
  const ov = state.data.overview;
  const tot = ov.totals_24h;
  const accs = ov.accounts;
  const usable = accs.filter((a) => USABLE.has(a.state)).length;
  const tokens = tot.input_tokens + tot.output_tokens + tot.cache_creation_input_tokens + tot.cache_read_input_tokens;
  const errShare = tot.requests ? tot.errors / tot.requests : 0;
  const hitRate = rowCacheRate(tot);
  const switched = tot.switched;
  const metric = state.ui.ovMetric;
  const spend = typeof ov.spend_today_usd === 'number' ? ov.spend_today_usd : null;
  const filter = state.ui.ovRequests;
  const latest = (state.data.requests || []).filter((r) => filter === 'all' || (filter === 'paid' ? r.paid : (r.provider || 'anthropic') === filter)).slice(0, REQUESTS_SHOWN);
  return h(
    'div',
    { class: 'screen' },
    pageHeader(t('ov.title'), t('ov.subtitle')),
    h(
      'div',
      { class: ['figures', spend != null && 'figures-7'] },
      figure(t('ov.fig.requests'), fmt.int(tot.requests)),
      figure(t('ov.fig.tokens'), fmt.compact(tokens), fmt.compact(tokens) !== fmt.int(tokens) ? fmt.int(tokens) : null),
      figure(t('ov.fig.accounts'), h('span', String(usable), h('span', { class: 'figure-of' }, ` / ${accs.length}`)), accs.length ? null : t('acc.empty.title')),
      figure(t('ov.fig.keys'), h('span', String(tot.active_keys), h('span', { class: 'figure-of' }, ` / ${ov.keys_total}`)), t('ov.fig.keysHint')),
      figure(t('ov.fig.errors'), fmt.int(tot.errors), t('ov.fig.errorShare', { pct: fmt.pct1(errShare) }), { class: ['figure', tot.errors > 0 && 'figure-alert'] }),
      figure(
        t('ov.fig.cache'),
        h('span', { title: t('ov.fig.cacheTitle') }, hitRate == null ? t('common.none') : fmt.pct1(hitRate)),
        switched == null ? null : h('span', { title: t('ov.fig.switchedTitle') }, tn('ov.fig.switched', switched)),
      ),
      spend == null ? null : figure(t('ov.fig.spend'), h('span', { title: t('ov.fig.spendTitle') }, fmt.usd(spend)), t('ov.fig.spendSub')),
    ),
    accs.length
      ? h('section', { class: 'section' }, h('div', { class: 'section-head' }, h('h2', { class: 'section-title' }, t('ov.accounts')), h('p', t('ov.thresholdNote', { pct: fmt.pct(threshold()) }))), h('div', { class: 'acc-grid' }, accs.map((a) => accountCard(a, now))))
      : emptyState(null, t('ov.noAccounts'), btn(t('acc.add'), { variant: 'primary', 'data-action': 'acc-add' }, 'plus')),
    ov.keys_total === 0 ? emptyState(null, t('ov.noKeys'), btn(t('keys.create'), { variant: 'primary', 'data-action': 'key-create' }, 'plus')) : null,
    card(
      t('ov.activity'),
      segmented('ov-metric', METRICS, metric, (m) => t(`metric.${m}`), t('usage.metric')),
      h('p', { class: 'card-sub' }, t(`ov.activity.sub.${metric}`)),
      chartBlock('ov', state.data.ovSeries, 'key', metric),
    ),
    card(
      t('ov.latest'),
      h('div', { class: 'card-tools' }, segmented('ov-requests', REQUEST_FILTERS, filter, (p) => (p === 'all' ? t('provider.all') : p === 'paid' ? t('provider.paid') : providerName(p)), t('ov.latest.filter')), h('span', { class: 'live' }, h('span', { class: 'live-dot', 'aria-hidden': 'true' }), t('ov.latest.live'))),
      requestsTable(latest),
      latest.length ? h('p', { class: 'card-more small' }, h('a', { href: hashOf('ledger') }, t('ov.latest.all'))) : null,
    ),
    Array.isArray(ov.sessions) ? card(t('ov.sessions'), null, h('p', { class: 'card-sub' }, t('ov.sessions.sub')), sessionsTable(ov.sessions, accs, now)) : null,
  );
}

const SESSIONS_SHOWN = 12;

function reasonLabel(reason) {
  return has(`reason.${reason}`) ? t(`reason.${reason}`) : String(reason);
}

function sessionsTable(sessions, accs, now) {
  if (!sessions.length) return h('p', { class: 'empty-inline' }, t('ov.sessions.empty'));
  const names = new Map(accs.map((a) => [a.id, a.name]));
  const rows = [...sessions].sort((a, b) => b.last_seen_at - a.last_seen_at || String(a.session_id).localeCompare(String(b.session_id))).slice(0, SESSIONS_SHOWN);
  return h(
    'div',
    { class: 'table-wrap' },
    h(
      'table',
      { class: 'table table-compact' },
      h(
        'thead',
        h(
          'tr',
          h('th', t('ses.col.session')),
          h('th', t('ses.col.account')),
          h('th', t('ses.col.bucket')),
          h('th', t('ses.col.reason')),
          h('th', { class: 'r' }, t('ses.col.requests')),
          h('th', { class: 'r' }, t('ses.col.inFlight')),
          h('th', t('ses.col.last')),
        ),
      ),
      h(
        'tbody',
        rows.map((x) => {
          const bucket = x.bucket || 'shared';
          const help = `reason.${x.reason}.help`;
          return h(
            'tr',
            { 'data-key': `${x.session_id}:${bucket}` },
            h('td', h('span', { class: 'mono small', title: x.session_id }, String(x.session_id).slice(0, 8))),
            h('td', h('span', { class: 'truncate cell-name', title: names.get(x.account_id) || x.account_id }, names.get(x.account_id) || x.account_id)),
            h('td', t(`bucket.${bucket}`)),
            h('td', h('span', { class: 'reason', title: has(help) ? t(help) : null }, reasonLabel(x.reason))),
            h('td', { class: 'r num' }, fmt.int(x.requests)),
            h('td', { class: 'r num' }, fmt.int(x.in_flight ?? 0)),
            h('td', { class: 'nowrap', title: fmt.full(x.last_seen_at * 1000) }, fmt.ago(x.last_seen_at, now)),
          );
        }),
      ),
    ),
  );
}

function probeResultNote() {
  const r = state.ui.probeResult;
  if (!r) return null;
  return h(
    'div',
    { class: ['note', 'probe-result', r.kind === 'ok' ? null : 'note-warn'], role: 'status', 'data-key': 'probe-result' },
    icon(r.kind === 'ok' ? 'check' : 'alert', 16),
    h('div', { class: 'probe-lines' }, r.lines().map((l) => h('p', l))),
    iconBtn(t('acc.probe.dismiss'), 'x', { 'data-action': 'probe-dismiss' }),
  );
}

// ---------------------------------------------------------------- requests ledger

// Most recent first, as the server orders the ledger.
const byRecent = (a, b) => b.ts_ms - a.ts_ms || b.id - a.id;

// The first page the ledger screen shows: the latest rows, or those before the chosen time.
function ledgerPath() {
  const before = state.ui.ledger.before;
  return `/api/requests?limit=${LEDGER_PAGE}${before != null ? `&before=${before}` : ''}`;
}

// Adds rows to the held ones, a row already held being replaced by its newer copy.
function holdRows(rows) {
  const L = state.ui.ledger;
  const byId = new Map(L.held.map((r) => [r.id, r]));
  for (const r of rows) byId.set(r.id, r);
  L.held = [...byId.values()].sort(byRecent);
}

// A first page fetched while older pages are held. Its rows join them, unless more rows arrived
// since the last refresh than a page holds: rows would then be missing in between, and the view
// starts over from this page.
function mergeFirstPage(page) {
  const L = state.ui.ledger;
  if (!L.held) return;
  const oldestFresh = page.rows[page.rows.length - 1];
  if (page.next && oldestFresh && L.held.length && byRecent(oldestFresh, L.held[0]) < 0) {
    L.held = null;
    L.next = null;
    return;
  }
  holdRows(page.rows);
}

async function fetchLedger() {
  const gen = state.ui.ledger.gen;
  const path = ledgerPath();
  const page = await getPage(path);
  // An answer for a view the owner has left since is not shown.
  if (gen !== state.ui.ledger.gen) return state.data.ledger;
  mergeFirstPage(page);
  return page;
}

// Fetches the page after the rows shown and adds it to them.
async function loadOlder() {
  const L = state.ui.ledger;
  const first = state.data.ledger;
  if (L.loading || !first) return;
  const next = L.held ? L.next : first.next;
  if (!next) return;
  const gen = L.gen;
  L.loading = true;
  L.error = null;
  render();
  try {
    const page = await getPage(next);
    if (gen !== L.gen) return;
    if (!L.held) L.held = [...first.rows];
    holdRows(page.rows);
    L.next = page.next;
  } catch (e) {
    if (gen === L.gen && !(e instanceof ApiError && e.status === 401)) L.error = () => serverMessage(e);
  } finally {
    if (gen === L.gen) L.loading = false;
    render();
    // With nothing older left the button is gone: focus goes to the line that says so.
    if (!L.next && L.held) requestAnimationFrame(() => document.getElementById('ledger-end')?.focus({ preventScroll: true }));
  }
}

// Shows the rows before a time (ms), or the latest rows again with null.
function showLedgerBefore(ms) {
  const L = state.ui.ledger;
  L.gen += 1;
  L.before = ms;
  L.draft = null;
  L.held = null;
  L.next = null;
  L.loading = false;
  L.error = null;
  delete state.data.ledger;
  render();
  refresh();
}

// The value of a datetime-local input as unix ms in this browser's time zone, null when empty,
// NaN when unreadable.
function localInputMs(value) {
  const v = String(value || '').trim();
  if (!v) return null;
  const ms = new Date(v).getTime();
  return Number.isFinite(ms) ? ms : NaN;
}

// A unix ms time as a datetime-local value, in this browser's time zone.
function localInputValue(ms) {
  const d = new Date(ms);
  const p = (n) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}T${p(d.getHours())}:${p(d.getMinutes())}`;
}

function screenLedger() {
  const L = state.ui.ledger;
  const first = state.data.ledger;
  const rows = L.held ?? first.rows;
  const next = L.held ? L.next : first.next;
  const filter = L.filter;
  const shown = rows.filter((r) => filter === 'all' || (filter === 'paid' ? r.paid : (r.provider || 'anthropic') === filter));
  const live = L.before == null;
  return h(
    'div',
    { class: 'screen' },
    pageHeader(t('ledger.title'), t('ledger.subtitle'), btn(t('ledger.export'), { 'data-action': 'ledger-export' }, 'download')),
    h(
      'form',
      { class: 'card ledger-jump', id: 'ledger-jump', novalidate: true, 'data-key': 'ledger-jump' },
      h(
        'div',
        { class: 'field' },
        h('label', { for: 'ledger-before', class: 'field-label' }, t('ledger.before')),
        h(
          'div',
          { class: 'inline-add' },
          h('input', { id: 'ledger-before', type: 'datetime-local', value: L.draft ?? (L.before != null ? localInputValue(L.before) : ''), 'data-input': 'ledger-before', 'aria-describedby': 'ledger-before-help' }),
          h('button', { type: 'submit', class: 'btn btn-secondary' }, h('span', t('ledger.show'))),
          live ? null : btn(t('ledger.latest'), { 'data-action': 'ledger-latest' }),
        ),
        h('p', { class: 'field-help', id: 'ledger-before-help' }, live ? t('ledger.beforeHelp') : t('ledger.beforeShown', { when: fmt.full(L.before) })),
      ),
    ),
    h(
      'section',
      { class: 'card', 'aria-labelledby': 'ledger-rows-title', 'data-key': 'ledger-rows' },
      h(
        'div',
        { class: 'card-head card-head-wrap' },
        h('h2', { id: 'ledger-rows-title' }, live ? t('ledger.rows') : t('ledger.rowsBefore')),
        h(
          'div',
          { class: 'card-tools' },
          segmented('ledger-filter', REQUEST_FILTERS, filter, (p) => (p === 'all' ? t('provider.all') : p === 'paid' ? t('provider.paid') : providerName(p)), t('ov.latest.filter')),
          live ? h('span', { class: 'live' }, h('span', { class: 'live-dot', 'aria-hidden': 'true' }), t('ov.latest.live')) : null,
        ),
      ),
      h('p', { class: 'card-sub' }, filter === 'all' ? tn('ledger.count', rows.length) : tn('ledger.countFiltered', shown.length, { total: fmt.int(rows.length) })),
      requestsTable(shown, { dated: true, empty: rows.length ? t('ledger.emptyFilter') : live ? t('ov.latest.empty') : t('ledger.emptyBefore') }),
      said(L.error) ? h('p', { class: 'inline-error', role: 'alert' }, icon('alert', 14), h('span', said(L.error))) : null,
      next
        ? h('div', { class: 'ledger-more' }, h('button', { type: 'button', class: 'btn btn-secondary', 'data-action': 'ledger-older', disabled: L.loading, 'aria-busy': L.loading ? 'true' : null }, icon('down'), h('span', t(L.loading ? 'ledger.loading' : 'ledger.older'))))
        : rows.length
          ? h('p', { class: 'ledger-more muted small', id: 'ledger-end', tabindex: '-1' }, t('ledger.end'))
          : null,
    ),
  );
}

// The export: CSV or JSON, every row of an optional time range, fetched with the admin token
// (a plain link could not carry it) and saved from memory.
function openExportDialog() {
  const d = dialog({ title: t('export.title') });
  let format = 'csv';
  const formats = h(
    'fieldset',
    { class: 'field' },
    h('legend', { class: 'field-label' }, t('export.format')),
    h(
      'div',
      { class: 'radio-cards' },
      EXPORT_FORMATS.map((f) => {
        const input = h('input', { type: 'radio', name: 'exp-format', value: f, checked: f === format });
        input.addEventListener('change', () => {
          format = f;
          formats.querySelectorAll('.radio-card').forEach((c) => c.classList.toggle('is-on', c.contains(input)));
        });
        return h('label', { class: ['radio-card', f === format && 'is-on'] }, input, h('span', h('span', { class: 'radio-title' }, t(`export.${f}`)), h('span', { class: 'radio-help' }, t(`export.${f}Help`))));
      }),
    ),
  );
  const from = h('input', { id: 'exp-from', type: 'datetime-local', 'aria-describedby': 'exp-from-help' });
  const to = h('input', { id: 'exp-to', type: 'datetime-local', 'aria-describedby': 'exp-to-help' });
  d.setBody(
    h('p', { class: 'small' }, t('export.intro')),
    formats,
    h('div', { class: 'two-col' }, field(t('export.from'), from, t('export.fromHelp'), 'exp-from'), field(t('export.to'), to, t('export.toHelp'), 'exp-to')),
  );
  const cancel = btn(t('common.cancel'));
  const go = btn(t('export.download'), { variant: 'primary' }, 'download');
  cancel.addEventListener('click', () => d.close());
  go.addEventListener('click', async () => {
    d.error(null);
    const fromMs = localInputMs(from.value);
    const toMs = localInputMs(to.value);
    if (Number.isNaN(fromMs) || Number.isNaN(toMs)) return d.error(t('export.badDate'));
    if (fromMs != null && toMs != null && toMs < fromMs) return d.error(t('export.toBeforeFrom'));
    const q = new URLSearchParams({ format });
    if (fromMs != null) q.set('from', String(fromMs));
    if (toMs != null) q.set('to', String(toMs));
    try {
      const file = await busy(go, 'export.preparing', () => download(`/api/requests/export?${q}`, format === 'csv' ? 'text/csv' : 'application/json'));
      const name = file.name || `poolgate-requests.${format}`;
      saveBlob(file.blob, name);
      toast(t('export.done', { name }));
      d.close();
    } catch (e) {
      if (e instanceof ApiError && e.status === 401) return;
      d.error(e instanceof ApiError && e.code === 'cut_short' ? t('export.cutShort') : serverMessage(e));
    }
  });
  d.setFoot(cancel, go);
  d.focusFirst();
}

// Hands a file held in memory to the browser's downloads.
function saveBlob(blob, name) {
  const url = URL.createObjectURL(blob);
  const a = h('a', { href: url, download: name, hidden: true });
  document.body.append(a);
  a.click();
  a.remove();
  // Revoked once the browser has had time to start the download.
  setTimeout(() => URL.revokeObjectURL(url), 60000);
}

function screenAccounts(now) {
  const accs = state.data.accounts || [];
  const add = btn(t('acc.add'), { variant: 'primary', 'data-action': 'acc-add' }, 'plus');
  if (!accs.length) {
    return h('div', { class: 'screen' }, pageHeader(t('acc.title'), t('acc.subtitle')), emptyState(t('acc.empty.title'), t('acc.empty.body'), add));
  }
  const probeBusy = state.ui.probeBusy;
  const probe = btn(t(probeBusy ? 'acc.probe.busy' : 'acc.probe.all'), { 'data-action': 'acc-probe-all', disabled: probeBusy, 'aria-busy': probeBusy ? 'true' : null }, 'rotate');
  return h(
    'div',
    { class: 'screen' },
    pageHeader(t('acc.title'), t('acc.subtitle'), [probe, add]),
    probeResultNote(),
    h(
      'div',
      { class: 'card card-flush' },
      h(
        'div',
        { class: 'table-wrap' },
        h(
          'table',
          { class: 'table table-accounts table-sticky-end' },
          h(
            'thead',
            h(
              'tr',
              h('th', t('acc.col.account')),
              h('th', { class: 'col-state' }, t('acc.col.state')),
              h('th', { class: 'col-quota' }, t('acc.col.quota')),
              h('th', t('acc.col.pools')),
              h('th', { class: 'r', title: t('acc.priority.help') }, t('acc.col.priority')),
              h('th', { class: 'r' }, h('span', { class: 'sr-only' }, t('acc.col.actions'))),
            ),
          ),
          h(
            'tbody',
            accs.map((a) =>
              h(
                'tr',
                { 'data-key': a.id, class: a.enabled ? null : 'row-off' },
                h(
                  'td',
                  { class: 'cell-main' },
                  h('div', { class: 'acc-name' }, h('span', { class: 'truncate strong', title: a.name }, a.name), providerBadge(a)),
                  h('div', { class: 'truncate muted small', title: accountSubline(a) }, accountSubline(a)),
                  h('div', { class: 'truncate muted small acc-last', title: a.last_used_at ? fmt.full(a.last_used_at * 1000) : null }, t('acc.lastUsedLine', { when: fmt.ago(a.last_used_at, now) })),
                  rowError(a.id),
                ),
                h(
                  'td',
                  h('div', { class: 'state-cell' }, toggleSwitch(a.enabled, t('acc.enable', { name: a.name }), { 'data-action': 'acc-toggle', 'data-id': a.id }), stateBadge(a, now, { compact: true })),
                  a.state === 'exhausted' && a.state_until
                    ? h('div', { class: 'small text-err' }, t('state.until', { when: fmt.until(a.state_until, now) }))
                    : a.state === 'needs_login'
                      ? h('div', reviveButton(a, { class: 'btn btn-ghost btn-sm btn-inline' }))
                      : a.active_sessions
                        ? h('div', { class: 'muted small', title: t('acc.sessionsTitle') }, tn('acc.sessions', a.active_sessions))
                        : null,
                  h('div', { class: 'signin-cell small' }, signinValidity(a, now)),
                ),
                h('td', { class: 'quota-cell' }, h('div', { class: 'quota-meters' }, accountMeters(a, now)), refusalNote(a, now), deniedNote(a, now), probeNote(a, now)),
                h('td', h('div', { class: 'chips-edit' }, chips(a.pools), iconBtn(t('acc.pools.title', { name: a.name }), 'edit', { 'data-action': 'acc-pools', 'data-id': a.id }))),
                h('td', { class: 'r num' }, String(a.priority)),
                h(
                  'td',
                  { class: 'r nowrap' },
                  h(
                    'div',
                    { class: 'row-actions' },
                    isApiKey(a)
                      ? iconBtn(t('acc.newKeyNamed', { name: a.name }), 'key', { 'data-action': 'acc-edit', 'data-id': a.id })
                      : iconBtn(t('acc.reloginNamed', { name: a.name }), 'login', { 'data-action': 'acc-relogin', 'data-id': a.id }),
                    iconBtn(t('common.editNamed', { name: a.name }), 'edit', { 'data-action': 'acc-edit', 'data-id': a.id }),
                    iconBtn(t('common.deleteNamed', { name: a.name }), 'trash', { 'data-action': 'acc-delete', 'data-id': a.id, danger: true }),
                  ),
                ),
              ),
            ),
          ),
        ),
      ),
    ),
  );
}

// How to point a laptop at poolgate, without any secret: the device URL is shown only when a
// key is created or its secret renewed. The first way needs only the address devices reach,
// the public URL of the settings.
function setupHelp() {
  const set = state.data.settings;
  const cmd = setupCommand();
  const mode = set?.key_requests;
  return card(
    t('setup.title'),
    null,
    h('p', { class: 'small' }, t('setup.intro')),
    // The open window's card carries the same warning, next to its command.
    windowCard() ? null : publicUrlWarning(),
    h(
      'ol',
      { class: 'setup-ways small' },
      h('li', t(mode === 'window' ? 'setup.wayRequestWindow' : 'setup.wayRequest', { cmd, span: fmt.span(state.ui.winMinutes * 60) }), mode === 'off' || mode === false ? [' ', h('a', { href: hashOf('settings') }, t('setup.wayRequestOff'))] : null),
      h('li', t('setup.way1')),
      h('li', t('setup.way2')),
      h('li', t('setup.way3')),
    ),
    disclosure('setup-more', t('setup.more'), h('div', { class: 'disclosure-body small' }, h('p', t('setup.addresses')), h('p', t('setup.firstOnly')), h('p', t('setup.ifDown')))),
    h('p', { class: 'note' }, icon('info', 16), h('span', t('setup.doctor'))),
  );
}

// A <details> that stays open across redraws once the owner opens it; `name` identifies it.
function disclosure(name, summary, ...body) {
  return h('details', { class: 'disclosure', 'data-disclosure': name, open: state.ui.open.has(name) }, h('summary', summary), ...body);
}

// The command a computer runs to ask for a key, with the address devices reach.
function setupCommand() {
  return `poolgate setup --server ${state.data.settings?.public_url || t('setup.wayRequestServer')}`;
}

// Seconds left before the key request window closes, counted from when its answer came.
function windowLeft() {
  const w = state.data.keyWindow;
  if (!w?.open) return 0;
  return Math.max(0, w.seconds_left - Math.floor((Date.now() - w.received) / 1000));
}

// m:ss, or h:mm:ss for an hour or more.
function clock(secs) {
  const hh = Math.floor(secs / 3600);
  const mm = Math.floor((secs % 3600) / 60);
  const ss = String(secs % 60).padStart(2, '0');
  return hh ? `${hh}:${String(mm).padStart(2, '0')}:${ss}` : `${mm}:${ss}`;
}

// Opens the key request window for the chosen length, or moves its end to that length from now.
async function openKeyWindow() {
  const w = await post('/api/enrollments/window', { minutes: state.ui.winMinutes });
  state.data.keyWindow = { ...w, received: Date.now() };
  render();
  return w;
}

// The "Add a computer" button, offered when the server takes key requests only while its
// owner holds them open.
function addComputerButton() {
  if (state.data.settings?.key_requests !== 'window') return null;
  const m = state.ui.winMinutes;
  return h(
    'div',
    { class: 'win-open' },
    btn(t('keys.addComputer'), { 'data-action': 'win-open', title: t('keys.addComputerTitle', { span: fmt.span(m * 60) }) }, 'plus'),
    h('label', { for: 'win-minutes', class: 'sr-only' }, t('win.length')),
    h(
      'select',
      { id: 'win-minutes', class: 'win-minutes', 'data-change': 'win-minutes', value: String(m), title: t('win.length') },
      WINDOW_MINUTES.map((v) => h('option', { value: String(v), selected: v === m }, fmt.span(v * 60))),
    ),
  );
}

// Under "always", a reminder that any computer reaching the server may ask for a key.
function alwaysNote() {
  if (state.data.settings?.key_requests !== 'always') return null;
  return h('p', { class: 'note', 'data-key': 'always-note' }, icon('info', 16), h('span', t('keys.alwaysNote'), ' ', h('a', { href: hashOf('settings') }, t('keys.alwaysChange'))));
}

// True when a public URL names every address of the server (0.0.0.0 or ::): what a server bound
// to every address shows when no public URL is set. No device can use it.
function publicUrlUnusable(url) {
  try {
    const host = new URL(url).hostname;
    return host === '0.0.0.0' || host === '[::]';
  } catch {
    return false;
  }
}

// Whether an IPv4 address, as four numbers, is on this machine or a private network: loopback,
// 10/8, 172.16/12, 192.168/16, link-local 169.254/16, or 100.64/10 (carrier-grade NAT, where
// mesh VPNs give their encrypted addresses).
function privateV4([a, b]) {
  return a === 127 || a === 10 || (a === 172 && b >= 16 && b < 32) || (a === 192 && b === 168) || (a === 169 && b === 254) || (a === 100 && b >= 64 && b < 128);
}

// The eight groups of an IPv6 address in the compressed form URL writes, null when unreadable.
function ipv6Groups(text) {
  const halves = text.split('::');
  if (halves.length > 2) return null;
  const part = (s) => (s ? s.split(':').map((g) => Number.parseInt(g, 16)) : []);
  const head = part(halves[0]);
  const tail = halves.length === 2 ? part(halves[1]) : [];
  const fill = 8 - head.length - tail.length;
  if (fill < 0 || (halves.length === 1 && fill !== 0) || [...head, ...tail].some((g) => !Number.isInteger(g) || g < 0 || g > 0xffff)) return null;
  return [...head, ...new Array(fill).fill(0), ...tail];
}

// The rule `poolgate setup` and `poolgate login` apply to http:// addresses: the host must be on
// this machine or a private network (a private, loopback, link-local or 100.64/10 address, a
// unique local IPv6 address, a single-label name, or a name under .local, .lan, .home.arpa or
// .internal). `host` is a URL's hostname.
function isPrivateHost(host) {
  if (host.startsWith('[')) {
    const g = ipv6Groups(host.slice(1, -1));
    if (!g) return false;
    if (g.slice(0, 5).every((x) => x === 0) && g[5] === 0xffff) return privateV4([g[6] >> 8, g[6] & 0xff]);
    const loopback = g.slice(0, 7).every((x) => x === 0) && g[7] === 1;
    return loopback || (g[0] & 0xfe00) === 0xfc00 || (g[0] & 0xffc0) === 0xfe80;
  }
  if (/^\d+\.\d+\.\d+\.\d+$/.test(host)) return privateV4(host.split('.').map(Number));
  const name = host.replace(/\.+$/, '').toLowerCase();
  return !!name && (!name.includes('.') || ['.local', '.lan', '.home.arpa', '.internal'].some((s) => name.endsWith(s)));
}

// The origin of `url` when it is an http:// address of a host neither local nor private, which
// `poolgate setup` refuses without --insecure-http; null otherwise. A URL that names every
// address of the server has its own warning.
function publicHttpOrigin(url) {
  if (!url || publicUrlUnusable(url)) return null;
  try {
    const u = new URL(url);
    return u.protocol === 'http:' && !isPrivateHost(u.hostname) ? u.origin : null;
  } catch {
    return null;
  }
}

// On the Keys screen, when the commands shown name an address devices cannot use, or one that
// would send device keys in clear across a public network.
function publicUrlWarning() {
  const url = state.data.settings?.public_url;
  const clear = publicHttpOrigin(url);
  if (clear) return h('p', { class: 'note note-warn', 'data-key': 'public-url-warning' }, icon('alert', 16), h('span', t('keys.plainHttp', { url: clear }), ' ', h('a', { href: hashOf('settings') }, t('keys.publicUrlSet'))));
  if (!publicUrlUnusable(url)) return null;
  return h('p', { class: 'note note-warn', 'data-key': 'public-url-warning' }, icon('alert', 16), h('span', t('keys.publicUrlUnusable', { url }), ' ', h('a', { href: hashOf('settings') }, t('keys.publicUrlSet'))));
}

// An address devices could use instead of an unusable public URL: this page's host with the
// public URL's port. None when this page is opened on the machine itself, whose loopback
// address other computers cannot reach.
function publicUrlSuggestion(url) {
  if (!publicUrlUnusable(url)) return null;
  const host = location.hostname;
  if (!host || host === 'localhost' || host === '[::1]' || /^127\./.test(host)) return null;
  try {
    const u = new URL(url);
    return `${u.protocol}//${host}${u.port ? `:${u.port}` : ''}`;
  } catch {
    return null;
  }
}

// While key requests are open: the time left, what to run on the computer, and a way to close
// them. The time left is redrawn every second by the window clock.
function windowCard() {
  const left = windowLeft();
  if (state.data.settings?.key_requests !== 'window' || !left) return null;
  return h(
    'section',
    { class: 'card win-card', 'aria-labelledby': 'win-title', 'data-key': 'key-window' },
    h(
      'div',
      { class: 'card-head' },
      h('h2', { id: 'win-title' }, t('win.title')),
      h('span', { class: 'badge st-ready num', id: 'win-left' }, t('win.left', { left: clock(left) })),
    ),
    h('p', { class: 'card-sub' }, t('win.body', { cmd: setupCommand() })),
    publicUrlWarning(),
    h('div', { class: 'btn-row' }, btn(t('win.close'), { 'data-action': 'win-close' }, 'x')),
  );
}

// Redraws the time left every second while the window is open on the Keys screen; at its end
// the screen is refreshed from the server.
let windowClock = null;
function syncWindowClock() {
  const wanted = state.authed && state.route === 'keys' && windowLeft() > 0;
  if (wanted && !windowClock) {
    windowClock = setInterval(() => {
      const left = windowLeft();
      const el = document.getElementById('win-left');
      if (el) el.textContent = t('win.left', { left: clock(left) });
      if (!left || state.route !== 'keys' || !state.authed) {
        clearInterval(windowClock);
        windowClock = null;
        if (state.authed) refresh();
      }
    }, 1000);
  } else if (!wanted && windowClock) {
    clearInterval(windowClock);
    windowClock = null;
  }
}

// The key requests computers have posted: name, code to compare, age, origin, and what the
// owner can do. Every value from a request is unauthenticated input and goes in as text.
function requestsCard(now) {
  const list = keyRequests();
  if (!list.length) return null;
  return h(
    'section',
    { class: 'card', 'aria-labelledby': 'enr-title', 'data-key': 'key-requests' },
    h('div', { class: 'card-head' }, h('h2', { id: 'enr-title' }, t('enr.title'))),
    h('p', { class: 'card-sub' }, t('enr.sub')),
    h(
      'ul',
      { class: 'enr-list' },
      list.map((r) => {
        const when = t('enr.when', { ago: fmt.agoSecs(r.created_at, now), until: fmt.untilSecs(r.expires_at, now) });
        return h(
          'li',
          { class: 'enr-row', 'data-key': r.id },
          h(
            'div',
            { class: 'enr-main' },
            h('div', { class: 'truncate strong', title: r.name }, h('bdi', r.name)),
            h('div', { class: 'muted small' }, h('span', { class: 'nowrap', title: fmt.full(r.created_at * 1000) }, when), r.remote ? [' · ', h('span', { class: 'nowrap' }, t('enr.from', { addr: r.remote }))] : null),
            r.state === 'pending' && twinsOf(r) ? h('div', { class: 'small enr-twin' }, icon('alert', 14), h('span', t('enr.twin'))) : null,
          ),
          h('p', { class: 'enr-code' }, h('span', { class: 'sr-only' }, `${t('enr.code')} `), r.code),
          r.state === 'pending'
            ? h(
                'div',
                { class: 'btn-row enr-actions' },
                btn(t('enr.approve'), { variant: 'primary', 'data-action': 'req-approve', 'data-id': r.id, 'aria-label': t('enr.approveNamed', { name: r.name, code: r.code }) }, 'check'),
                btn(t('enr.deny'), { 'data-action': 'req-deny', 'data-id': r.id, 'aria-label': t('enr.denyNamed', { name: r.name, code: r.code }) }, 'x'),
              )
            : h('span', { class: 'badge st-ready enr-actions' }, icon('check', 14), h('span', t('enr.approved'))),
        );
      }),
    ),
  );
}

function paidCell(k) {
  if (!k.allow_paid) return h('span', { class: 'muted small' }, t('keys.paid.off'));
  const spent = fmt.usd(k.paid_spent_today_usd ?? 0);
  return h(
    'span',
    { class: 'num', title: t('keys.paid.title') },
    k.paid_daily_cap_usd != null
      ? [h('span', { class: 'nowrap' }, spent), ' ', h('span', { class: 'nowrap' }, t('keys.paid.ofCap', { cap: fmt.usd(k.paid_daily_cap_usd) }))]
      : t('keys.paid.spent', { spent }),
  );
}

// Next to a key's name when it has limits: a mark that shows them in a tooltip when hovered,
// focused or pressed, and reads them out through its description.
function limitsMark(k) {
  if (!hasLimits(k)) return null;
  const desc = `lim-desc-${k.id}`;
  return [
    h('button', { type: 'button', class: 'limit-mark', 'data-limits': k.id, 'aria-label': t('keys.limits.mark', { name: k.name }), 'aria-describedby': desc }, icon('gauge', 14)),
    h('span', { class: 'sr-only', id: desc }, limitLines(k).join('. ')),
  ];
}

// Requests of the key in flight, against its own bound when it has one, and its model requests
// of the last minute against its per-minute limit.
function inFlightCell(k) {
  const now = fmt.int(k.in_flight ?? 0);
  return [
    h('span', { class: 'nowrap' }, k.max_in_flight != null ? `${now} / ${fmt.int(k.max_in_flight)}` : now),
    k.requests_per_minute != null ? h('div', { class: 'muted small nowrap' }, t('keys.perMinute.short', { now: fmt.int(k.requests_last_minute ?? 0), max: fmt.int(k.requests_per_minute) })) : null,
  ];
}

// Tokens of the key today against its daily budget, when it has one.
function todayCell(k) {
  if (k.tokens_per_day == null) return h('span', { class: 'muted' }, t('common.none'));
  const used = k.tokens_today ?? 0;
  const budget = k.tokens_per_day;
  const label = t('keys.col.today');
  return h(
    'div',
    { class: 'today-cell', title: t('keys.today.value', { used: fmt.int(used), budget: fmt.int(budget) }) },
    meter({
      label: '',
      utilization: used / budget,
      threshold: 1,
      now: nowSec(),
      valueText: t('keys.today.value', { used: fmt.compact(used), budget: fmt.compact(budget) }),
      ariaLabel: t('keys.today.aria', { label, used: fmt.int(used), budget: fmt.int(budget) }),
    }),
  );
}

function screenKeys(now) {
  const keys = state.data.keys || [];
  const create = btn(t('keys.create'), { variant: 'primary', 'data-action': 'key-create' }, 'plus');
  const add = addComputerButton();
  if (!keys.length) {
    return h('div', { class: 'screen' }, pageHeader(t('keys.title'), t('keys.subtitle'), add), alwaysNote(), windowCard(), requestsCard(now), emptyState(t('keys.empty.title'), t('keys.empty.body'), create), setupHelp());
  }
  return h(
    'div',
    { class: 'screen' },
    pageHeader(t('keys.title'), t('keys.subtitle'), add ? [add, create] : create),
    alwaysNote(),
    windowCard(),
    requestsCard(now),
    h(
      'div',
      { class: 'card card-flush', 'data-key': 'keys-table' },
      h(
        'div',
        { class: 'table-wrap' },
        h(
          'table',
          { class: 'table table-sticky-end' },
          h(
            'thead',
            h(
              'tr',
              h('th', t('keys.col.name')),
              h('th', t('keys.col.owner')),
              h('th', t('keys.col.route')),
              h('th', { class: 'col-state col-state-key' }, t('keys.col.state')),
              h('th', t('keys.col.lastUsed')),
              h('th', { class: 'r' }, t('keys.col.requests')),
              h('th', { class: 'r col-tokens' }, t('keys.col.tokens')),
              h('th', { class: 'r', title: t('keys.inFlight.title') }, t('keys.col.inFlight')),
              h('th', { title: t('keys.today.title') }, t('keys.col.today')),
              h('th', t('keys.col.paid')),
              h('th', { class: 'r' }, h('span', { class: 'sr-only' }, t('keys.col.actions'))),
            ),
          ),
          h(
            'tbody',
            keys.map((k) =>
              h(
                'tr',
                { 'data-key': k.id, class: k.enabled ? null : 'row-off' },
                h('td', { class: 'cell-main' }, h('div', { class: 'key-name' }, h('span', { class: 'truncate strong', title: k.name }, k.name), limitsMark(k)), h('div', { class: 'muted small mono' }, k.id), rowError(k.id)),
                h('td', h('span', { class: ['truncate', 'cell-name', !k.owner && 'muted'], title: k.owner || '' }, k.owner || t('common.none'))),
                h('td', h('div', { class: 'chips-edit' }, chips(k.route, { ordered: true }), iconBtn(t('keys.form.routeTitle', { name: k.name }), 'edit', { 'data-action': 'key-route', 'data-id': k.id }))),
                h('td', h('div', { class: 'state-cell key-state' }, toggleSwitch(k.enabled, t('keys.enable', { name: k.name }), { 'data-action': 'key-toggle', 'data-id': k.id }), keyBadge(k.enabled))),
                h('td', { class: 'nowrap', title: k.last_used_at ? fmt.full(k.last_used_at * 1000) : null }, fmt.ago(k.last_used_at, now)),
                h('td', { class: 'r num' }, fmt.int(k.requests_24h)),
                h('td', { class: 'r num col-tokens', title: fmt.int(k.tokens_24h) }, fmt.compact(k.tokens_24h)),
                h('td', { class: 'r num' }, inFlightCell(k)),
                h('td', todayCell(k)),
                h('td', paidCell(k)),
                h(
                  'td',
                  { class: 'r nowrap' },
                  h(
                    'div',
                    { class: 'row-actions' },
                    iconBtn(t('common.editNamed', { name: k.name }), 'edit', { 'data-action': 'key-edit', 'data-id': k.id }),
                    iconBtn(t('keys.rotateNamed', { name: k.name }), 'rotate', { 'data-action': 'key-rotate', 'data-id': k.id }),
                    iconBtn(t('common.deleteNamed', { name: k.name }), 'trash', { 'data-action': 'key-delete', 'data-id': k.id, danger: true }),
                  ),
                ),
              ),
            ),
          ),
        ),
      ),
    ),
    setupHelp(),
  );
}

const USAGE_COLS = [
  { id: 'label', key: 'usage.col.group', get: (r) => r.label ?? '' },
  { id: 'requests', key: 'usage.col.requests', get: (r) => r.requests },
  { id: 'errors', key: 'usage.col.errors', get: (r) => r.errors },
  { id: 'switched', key: 'usage.col.switched', get: (r) => r.switched ?? 0 },
  { id: 'input', key: 'usage.col.input', get: (r) => r.input_tokens },
  { id: 'output', key: 'usage.col.output', get: (r) => r.output_tokens },
  { id: 'cacheRead', key: 'usage.col.cacheRead', get: (r) => r.cache_read_input_tokens },
  { id: 'cacheWrite', key: 'usage.col.cacheWrite', get: (r) => r.cache_creation_input_tokens },
  // Rows with nothing sent sort below every rate.
  { id: 'cacheRate', key: 'usage.col.cacheRate', get: (r) => rowCacheRate(r) ?? -1 },
  { id: 'total', key: 'usage.col.total', get: rowTotal },
  { id: 'cost', key: 'usage.col.cost', get: (r) => costMicros(r) },
  { id: 'last', key: 'usage.col.last', get: (r) => r.last_ts_ms ?? 0 },
];

// Known cost of a row in micro-USD, from the exact sum when the server sends it.
const costMicros = (r) => r.cost_micros ?? Math.round((r.cost_usd ?? 0) * 1e6);

function usageCostCell(micros, paid, unknown, strong = false) {
  const title = paid ? tn('usage.costTitle', paid, { paid: fmt.int(paid), unknown: fmt.int(unknown) }) : null;
  return h('td', { class: ['r', 'num', 'nowrap', strong && 'strong'], title }, paid || micros ? fmt.usd(micros / 1e6) : h('span', { class: 'muted' }, t('common.none')));
}

function groupLabel(r, groupBy) {
  if (groupBy === 'provider' && r.group) return providerName(r.group);
  if (r.label) return r.label;
  return groupBy === 'owner' ? t('usage.noOwner') : t('usage.noValue');
}

function screenUsage(now) {
  const u = state.ui.usage;
  const rows = [...(state.data.summary || [])];
  const col = USAGE_COLS.find((c) => c.id === u.sort) || USAGE_COLS.find((c) => c.id === 'total');
  rows.sort((a, b) => {
    const va = col.get(a);
    const vb = col.get(b);
    // Rows without a label (no owner, no model) stay after the named ones in both directions.
    if (typeof va === 'string' && !va !== !vb) return va ? -1 : 1;
    const c = typeof va === 'string' ? va.localeCompare(vb, locale()) : va - vb;
    // Ties keep a fixed order so rows do not swap places on each refresh.
    return c * u.dir || String(a.group).localeCompare(String(b.group));
  });
  const totals = rows.reduce(
    (acc, r) => {
      acc.requests += r.requests;
      acc.errors += r.errors;
      acc.switched += r.switched ?? 0;
      acc.input_tokens += r.input_tokens;
      acc.output_tokens += r.output_tokens;
      acc.cache_read_input_tokens += r.cache_read_input_tokens;
      acc.cache_creation_input_tokens += r.cache_creation_input_tokens;
      acc.last_ts_ms = Math.max(acc.last_ts_ms ?? 0, r.last_ts_ms ?? 0) || null;
      acc.cost_micros += costMicros(r);
      acc.paid_requests += r.paid_requests ?? 0;
      acc.unknown_cost_requests += r.unknown_cost_requests ?? 0;
      return acc;
    },
    { requests: 0, errors: 0, switched: 0, input_tokens: 0, output_tokens: 0, cache_read_input_tokens: 0, cache_creation_input_tokens: 0, last_ts_ms: null, cost_micros: 0, paid_requests: 0, unknown_cost_requests: 0 },
  );
  const numCell = (v) => h('td', { class: 'r num' }, fmt.int(v));
  const rateCell = (v) => h('td', { class: 'r num' }, v == null ? t('common.none') : fmt.pct1(v));
  const totalRate = cacheRate(totals.cache_read_input_tokens, totals.cache_creation_input_tokens, totals.input_tokens);
  const groupName = t(`group.${u.group_by}`);
  const stale = state.data.seriesFor !== `${u.window}|${u.group_by}|${u.metric}`;

  return h(
    'div',
    { class: 'screen' },
    pageHeader(t('usage.title'), t('usage.subtitle')),
    h(
      'div',
      { class: 'filters' },
      h('div', { class: 'filter' }, h('span', { class: 'filter-label', id: 'f-win' }, t('usage.window')), segmented('usage-window', WINDOWS, u.window, (w) => t(`win.${w}`), t('usage.window'))),
      h(
        'div',
        { class: 'filter' },
        h('label', { class: 'filter-label', for: 'f-group' }, t('usage.group')),
        h('select', { id: 'f-group', 'data-change': 'usage-group', value: u.group_by }, GROUPS.map((g) => h('option', { value: g, selected: g === u.group_by }, t(`group.${g}`)))),
      ),
      h('div', { class: 'filter' }, h('span', { class: 'filter-label' }, t('usage.metric')), segmented('usage-metric', METRICS, u.metric, (m) => t(`metric.${m}`), t('usage.metric'))),
    ),
    h(
      'div',
      { class: ['stack', stale && 'is-stale'] },
      h(
        'div',
        { class: 'figures figures-5' },
        figure(t('ov.fig.requests'), fmt.int(totals.requests)),
        figure(t('ov.fig.tokens'), fmt.compact(rowTotal(totals)), fmt.compact(rowTotal(totals)) !== fmt.int(rowTotal(totals)) ? fmt.int(rowTotal(totals)) : null),
        figure(t('ov.fig.cache'), h('span', { title: t('ov.fig.cacheTitle') }, totalRate == null ? t('common.none') : fmt.pct1(totalRate))),
        figure(t('usage.col.switched'), h('span', { title: t('ov.fig.switchedTitle') }, fmt.int(totals.switched))),
        figure(
          t('usage.col.cost'),
          fmt.usd(totals.cost_micros / 1e6),
          [
            tn('usage.costSub', totals.paid_requests),
            totals.unknown_cost_requests ? ` · ${t('usage.costUnknown', { n: fmt.int(totals.unknown_cost_requests) })}` : '',
          ].join(''),
        ),
      ),
      card(t('usage.chart', { metric: t(`metric.${u.metric}`), group: groupName }), null, chartBlock('usage', state.data.series, u.group_by, u.metric)),
      h(
        'div',
        { class: 'card card-flush' },
        rows.length
          ? h(
              'div',
              { class: 'table-wrap' },
              h(
                'table',
                { class: 'table table-usage' },
                h(
                  'thead',
                  h(
                    'tr',
                    USAGE_COLS.map((c) => {
                      const active = c.id === u.sort;
                      return h(
                        'th',
                        { class: c.id === 'label' ? null : 'r', 'aria-sort': active ? (u.dir > 0 ? 'ascending' : 'descending') : 'none' },
                        h(
                          'button',
                          { type: 'button', class: ['th-sort', active && 'is-active'], 'data-action': 'sort', 'data-id': c.id, title: t('usage.sortBy', { col: t(c.key) }) },
                          h('span', c.id === 'label' ? groupName.charAt(0).toUpperCase() + groupName.slice(1) : t(c.key)),
                          icon(active ? (u.dir > 0 ? 'up' : 'down') : 'down', 12),
                        ),
                      );
                    }),
                  ),
                ),
                h(
                  'tbody',
                  rows.map((r) => {
                    const slot = peekSlot(u.group_by, r.group);
                    return h(
                      'tr',
                      { 'data-key': `${u.group_by}:${r.group}` },
                      h(
                        'td',
                        { class: 'cell-group' },
                        h(
                          'div',
                          { class: 'label-swatch' },
                          s('svg', { width: 10, height: 10, 'aria-hidden': 'true', class: 'swatch' }, s('rect', { width: 10, height: 10, rx: 2, class: `series-${slot ?? 'other'}` })),
                          h('span', { class: ['truncate', !r.label && 'muted'], title: groupLabel(r, u.group_by) }, groupLabel(r, u.group_by)),
                        ),
                      ),
                      numCell(r.requests),
                      h('td', { class: ['r', 'num', r.errors > 0 && 'text-err'] }, fmt.int(r.errors)),
                      numCell(r.switched ?? 0),
                      numCell(r.input_tokens),
                      numCell(r.output_tokens),
                      numCell(r.cache_read_input_tokens),
                      numCell(r.cache_creation_input_tokens),
                      rateCell(rowCacheRate(r)),
                      h('td', { class: 'r num strong' }, fmt.int(rowTotal(r))),
                      usageCostCell(costMicros(r), r.paid_requests ?? 0, r.unknown_cost_requests ?? 0),
                      h('td', { class: 'r nowrap', title: r.last_ts_ms ? fmt.full(r.last_ts_ms) : null }, r.last_ts_ms ? fmt.ago(Math.floor(r.last_ts_ms / 1000), now) : t('common.never')),
                    );
                  }),
                ),
                h(
                  'tfoot',
                  h(
                    'tr',
                    h('th', { scope: 'row' }, t('common.total')),
                    numCell(totals.requests),
                    numCell(totals.errors),
                    numCell(totals.switched),
                    numCell(totals.input_tokens),
                    numCell(totals.output_tokens),
                    numCell(totals.cache_read_input_tokens),
                    numCell(totals.cache_creation_input_tokens),
                    rateCell(totalRate),
                    h('td', { class: 'r num strong' }, fmt.int(rowTotal(totals))),
                    usageCostCell(totals.cost_micros, totals.paid_requests, totals.unknown_cost_requests, true),
                    h('td', { class: 'r nowrap' }, totals.last_ts_ms ? fmt.ago(Math.floor(totals.last_ts_ms / 1000), now) : t('common.never')),
                  ),
                ),
              ),
            )
          : h('p', { class: 'empty-inline' }, t('usage.empty')),
      ),
    ),
  );
}

function screenPools(now) {
  const pools = state.data.pools || [];
  const accs = new Map((state.data.accounts || []).map((a) => [a.id, a]));
  const keys = new Map((state.data.keys || []).map((k) => [k.id, k]));
  return h(
    'div',
    { class: 'screen' },
    pageHeader(t('pools.title'), t('pools.subtitle'), pools.length ? btn(t('acc.add'), { 'data-action': 'acc-add' }, 'plus') : null),
    h('p', { class: 'muted hint' }, icon('info', 14), h('span', t('pools.howto'))),
    pools.length
      ? h(
          'div',
          { class: 'pool-grid' },
          pools.map((p) => {
            const pAccs = p.account_ids.map((id) => accs.get(id)).filter(Boolean);
            const pKeys = p.key_ids.map((id) => keys.get(id)).filter(Boolean);
            return h(
              'section',
              { class: 'card pool-card', 'data-key': p.name, 'aria-labelledby': `pool-${p.name}` },
              h(
                'div',
                { class: 'card-head' },
                h('h2', { id: `pool-${p.name}`, class: 'mono-title' }, p.name),
                h('span', { class: ['badge', p.usable_accounts > 0 ? 'st-ready' : 'st-exhausted'] }, icon(p.usable_accounts > 0 ? 'check' : 'alert', 14), h('span', tn('pools.usable', p.usable_accounts, { total: fmt.int(p.account_ids.length) }))),
              ),
              h('p', { class: 'muted small' }, t('pools.meanNote')),
              h(
                'div',
                { class: 'pool-meters' },
                meter({ label: t('meter.session'), utilization: p.utilization_5h, resetsAt: undefined, threshold: threshold(), now }),
                meter({ label: t('meter.weekly'), utilization: p.utilization_7d, resetsAt: undefined, threshold: threshold(), now }),
              ),
              h('h3', { class: 'sub-title' }, t('pools.accounts')),
              pAccs.length
                ? h(
                    'ul',
                    { class: 'plain-list' },
                    pAccs.map((a) =>
                      h('li', { 'data-key': a.id }, h('span', { class: 'truncate list-name', title: a.name }, a.name), stateBadge(a, now, { compact: true }), btn(t('pools.editPools'), { class: 'btn btn-ghost btn-sm', 'data-action': 'acc-pools', 'data-id': a.id, 'aria-label': t('acc.pools.title', { name: a.name }) })),
                    ),
                  )
                : h('p', { class: 'muted small' }, t('pools.noAccounts')),
              h('h3', { class: 'sub-title' }, t('pools.keys')),
              pKeys.length
                ? h(
                    'ul',
                    { class: 'plain-list' },
                    pKeys.map((k) =>
                      h(
                        'li',
                        { 'data-key': k.id },
                        h('span', { class: 'truncate list-name', title: k.name }, k.name),
                        h('span', { class: 'muted small nowrap' }, t('pools.position', { n: k.route.indexOf(p.name) + 1 })),
                        btn(t('pools.editRoute'), { class: 'btn btn-ghost btn-sm', 'data-action': 'key-route', 'data-id': k.id, 'aria-label': t('keys.form.routeTitle', { name: k.name }) }),
                      ),
                    ),
                  )
                : h('p', { class: 'muted small' }, t('pools.noKeys')),
            );
          }),
        )
      : emptyState(null, t('pools.empty'), btn(t('acc.add'), { variant: 'primary', 'data-action': 'acc-add' }, 'plus')),
  );
}

// Under the public URL field, while the URL in effect names every address: why devices cannot
// use it and, when this page's address hints at a better one, a button that fills it in.
function publicUrlNote(saved, draft) {
  const suggestion = publicUrlSuggestion(saved);
  return h(
    'div',
    { class: 'note note-warn', role: 'note', 'data-key': 'set-url-warning' },
    icon('alert', 16),
    h(
      'div',
      h('p', t('set.publicUrlUnusable', { url: saved })),
      suggestion && draft.trim() !== suggestion ? h('div', { class: 'btn-row' }, btn(t('set.publicUrlUse', { url: suggestion }), { 'data-action': 'set-url-suggest', class: 'btn btn-secondary btn-sm' })) : null,
    ),
  );
}

function screenSettings() {
  const cur = state.data.settings;
  const d = state.ui.settingsDraft || settingsForm(cur);
  const probeChoices = cur.quota_probe_secs == null ? null : [...new Set([...PROBE_CHOICES, cur.quota_probe_secs, d.quota_probe_secs])].sort((a, b) => a - b);
  const dirty = Object.keys(settingsChanges().body).length > 0;
  const pct = Math.round(d.switch_threshold * 100);
  const ov = state.data.overview;
  const theme = storedTheme();
  return h(
    'div',
    { class: 'screen screen-narrow' },
    pageHeader(t('set.title'), t('set.subtitle')),
    h(
      'form',
      { class: 'card form settings-form', id: 'settings-form', novalidate: true },
      h(
        'div',
        { class: 'field' },
        h('div', { class: 'field-row' }, h('label', { for: 'set-thr', class: 'field-label' }, t('set.threshold')), h('output', { for: 'set-thr', class: 'thr-value num' }, fmt.pct(pct / 100))),
        h('input', { id: 'set-thr', type: 'range', min: '50', max: '100', step: '1', value: String(pct), 'data-input': 'set-thr', 'aria-describedby': 'set-thr-help', 'aria-valuetext': fmt.pct(pct / 100) }),
        h('p', { class: 'field-help', id: 'set-thr-help' }, t('set.thresholdHelp', { pct: fmt.pct(pct / 100) })),
      ),
      h(
        'fieldset',
        { class: 'field' },
        h('legend', { class: 'field-label' }, t('set.distribution')),
        h(
          'div',
          { class: 'radio-cards' },
          DISTRIBUTIONS.map((v) =>
            h(
              'label',
              { class: ['radio-card', d.distribute_sessions === v && 'is-on'] },
              h('input', { type: 'radio', name: 'set-dist', value: v, checked: d.distribute_sessions === v, 'data-input': 'set-dist' }),
              h('span', h('span', { class: 'radio-title' }, t(`set.dist.${v}`)), h('span', { class: 'radio-help' }, t(`set.dist.${v}Help`))),
            ),
          ),
        ),
        disclosure('adaptive-how', t('set.dist.how'), h('ul', { class: 'disclosure-body how-list small' }, ADAPTIVE_RULES.map((k) => h('li', t(`set.dist.how.${k}`))))),
      ),
      h(
        'div',
        { class: 'field' },
        h('label', { for: 'set-ttl', class: 'field-label' }, t('set.ttl')),
        h(
          'div',
          { class: 'inline-add' },
          h('input', { id: 'set-ttl', type: 'text', inputmode: 'decimal', value: d.ttl_text, 'data-input': 'set-ttl', autocomplete: 'off', spellcheck: 'false', class: 'input-num', 'aria-describedby': 'set-ttl-help' }),
          h('label', { for: 'set-ttl-unit', class: 'sr-only' }, t('set.ttlUnit')),
          h('select', { id: 'set-ttl-unit', 'data-input': 'set-ttl-unit', value: d.ttl_unit, class: 'input-unit' }, Object.keys(TTL_UNITS).map((u) => h('option', { value: u, selected: u === d.ttl_unit }, t(`set.ttlUnit.${u}`)))),
        ),
        h('p', { class: 'field-help', id: 'set-ttl-help' }, t('set.ttlHelp')),
      ),
      probeChoices
        ? h(
            'div',
            { class: 'field' },
            h('label', { for: 'set-probe', class: 'field-label' }, t('set.probe')),
            h(
              'select',
              { id: 'set-probe', 'data-input': 'set-probe', value: String(d.quota_probe_secs), class: 'input-probe', 'aria-describedby': 'set-probe-help' },
              probeChoices.map((v) => h('option', { value: String(v), selected: v === d.quota_probe_secs }, probeLabel(v))),
            ),
            h('p', { class: 'field-help', id: 'set-probe-help' }, t('set.probeHelp')),
          )
        : null,
      d.retention_text != null
        ? h(
            'div',
            { class: 'field' },
            h('label', { for: 'set-retention', class: 'field-label' }, t('set.retention')),
            h(
              'div',
              { class: 'inline-add' },
              h('input', { id: 'set-retention', type: 'text', inputmode: 'numeric', value: d.retention_text, 'data-input': 'set-retention', autocomplete: 'off', spellcheck: 'false', class: 'input-num', 'aria-describedby': 'set-retention-help' }),
              h('span', { class: 'muted' }, t('set.retentionUnit')),
            ),
            h('p', { class: 'field-help', id: 'set-retention-help' }, t('set.retentionHelp')),
          )
        : null,
      h(
        'div',
        { class: 'field' },
        h('label', { for: 'set-url', class: 'field-label' }, t('set.publicUrl')),
        h('input', { id: 'set-url', type: 'url', value: d.public_url, 'data-input': 'set-url', spellcheck: 'false', autocomplete: 'off', class: 'mono', 'aria-describedby': 'set-url-help' }),
        h('p', { class: 'field-help', id: 'set-url-help' }, t('set.publicUrlHelp')),
        publicUrlUnusable(cur.public_url) ? publicUrlNote(cur.public_url, d.public_url) : null,
      ),
      typeof cur.key_requests === 'string'
        ? h(
            'fieldset',
            { class: 'field', 'aria-describedby': 'set-key-requests-help' },
            h('legend', { class: 'field-label' }, t('set.keyRequests')),
            h('p', { class: 'field-help', id: 'set-key-requests-help' }, t('set.keyRequestsHelp')),
            h(
              'div',
              { class: 'radio-cards radio-cards-stack' },
              KEY_REQUEST_MODES.map((v) =>
                h(
                  'label',
                  { class: ['radio-card', d.key_requests === v && 'is-on'] },
                  h('input', { type: 'radio', name: 'set-keyreq', value: v, checked: d.key_requests === v, 'data-input': 'set-keyreq' }),
                  h('span', h('span', { class: 'radio-title' }, t(`set.keyRequests.${v}`)), h('span', { class: 'radio-help' }, t(`set.keyRequests.${v}Help`))),
                ),
              ),
            ),
          )
        : null,
      h(
        'div',
        { class: 'form-foot' },
        said(state.ui.settingsError) ? h('p', { class: 'inline-error', role: 'alert' }, icon('alert', 14), h('span', said(state.ui.settingsError))) : dirty ? h('p', { class: 'muted small' }, t('set.dirty')) : h('span'),
        h('div', { class: 'btn-row' }, dirty ? btn(t('common.cancel'), { 'data-action': 'set-reset' }) : null, h('button', { type: 'submit', class: 'btn btn-primary', disabled: !dirty || state.ui.settingsBusy }, h('span', t(state.ui.settingsBusy ? 'common.saving' : 'common.save')))),
      ),
    ),
    card(
      t('set.theme'),
      null,
      h(
        'fieldset',
        { class: 'field' },
        h('legend', { class: 'sr-only' }, t('set.theme')),
        segmented('theme', ['system', 'light', 'dark'], theme, (v) => t(`set.theme.${v}`), t('set.theme')),
      ),
    ),
    card(
      t('set.about'),
      null,
      h('dl', { class: 'facts' }, h('dt', t('set.version')), h('dd', { class: 'mono' }, ov.version), h('dt', t('set.upstream')), h('dd', { class: 'mono' }, ov.mock ? t('set.upstreamMock', { host: ov.upstream }) : ov.upstream)),
    ),
  );
}

const SCREENS = { overview: screenOverview, accounts: screenAccounts, keys: screenKeys, usage: screenUsage, ledger: screenLedger, pools: screenPools, settings: screenSettings };
const NEEDS = {
  overview: ['overview', 'settings', 'ovSeries', 'requests'],
  accounts: ['overview', 'accounts'],
  keys: ['overview', 'settings', 'keys', 'keyWindow'],
  usage: ['overview', 'summary', 'series'],
  ledger: ['overview', 'ledger'],
  pools: ['overview', 'settings', 'pools', 'accounts', 'keys'],
  settings: ['overview', 'settings'],
};
// Fetched with every screen, for the count on the navigation, but no screen waits for them.
const ALWAYS = ['enrollments'];

// ---------------------------------------------------------------- shell

function loginScreen() {
  // During a lockout the sign-in cannot be tried: that says why, and until when.
  const error = said(lockLeft() > 0 ? LOGIN_LOCKED : state.loginError);
  return h(
    'main',
    { class: 'login', id: 'login' },
    h(
      'form',
      { class: 'login-card', id: 'login-form', novalidate: true },
      h('div', { class: 'brand brand-lg' }, h('span', { class: 'brand-mark', 'aria-hidden': 'true' }, 'p'), h('span', t('app.name'))),
      h('h1', t('login.title')),
      // Lets password managers file the token under a stable name.
      h('input', { type: 'text', name: 'username', autocomplete: 'username', value: 'poolgate-admin', hidden: true, tabindex: '-1', 'aria-hidden': 'true' }),
      h('div', { class: 'field' }, h('label', { for: 'login-token', class: 'field-label' }, t('login.label')), h('input', { id: 'login-token', type: 'password', autocomplete: 'current-password', spellcheck: 'false', required: true, 'aria-describedby': 'login-help' })),
      error ? h('p', { class: 'inline-error', role: 'alert' }, icon('alert', 14), h('span', error)) : null,
      h('button', { type: 'submit', class: 'btn btn-primary btn-block', id: 'login-submit', disabled: lockLeft() > 0 }, h('span', t('login.submit'))),
      h('p', { class: 'field-help', id: 'login-help' }, t('login.help')),
      h('p', { class: 'field-help' }, t('login.keep')),
      languagePicker('lang-login', 'login-lang'),
    ),
  );
}

// The number of key requests waiting for the owner, on the Keys entry of the navigation.
// Approved requests are left out: nothing remains to do for them.
function requestsCount() {
  const n = keyRequests().filter((r) => r.state === 'pending').length;
  if (!n) return null;
  const label = tn('nav.requests', n);
  return h('span', { class: 'nav-count', title: label }, h('span', { 'aria-hidden': 'true' }, fmt.int(n)), h('span', { class: 'sr-only' }, label));
}

// A dot on the Keys entry of the navigation while key requests are open, from the last window
// state the Keys screen read; it goes at the first redraw after the window's end.
function windowMark() {
  if (state.data.settings?.key_requests !== 'window' || windowLeft() <= 0) return null;
  return h('span', { class: 'nav-open', title: t('nav.windowOpen') }, h('span', { class: 'sr-only' }, t('nav.windowOpen')));
}

function shell(now) {
  const ov = state.data.overview;
  const dark = effectiveTheme() === 'dark';
  const ready = NEEDS[state.route].every((k) => state.data[k] !== undefined);
  let content;
  if (ready) content = SCREENS[state.route](now);
  else if (state.fetchError && !state.offline) content = h('div', { class: 'screen' }, h('p', { class: 'inline-error', role: 'alert' }, icon('alert', 14), h('span', state.fetchError)));
  else content = h('div', { class: 'screen' }, state.slow ? h('p', { class: 'loading muted' }, t('app.loading')) : null);
  return h(
    'div',
    { class: 'layout' },
    h('a', { class: 'skip', href: '#main', 'data-action': 'skip' }, t('app.skip')),
    h(
      'aside',
      { class: 'side' },
      h('div', { class: 'brand' }, h('span', { class: 'brand-mark', 'aria-hidden': 'true' }, 'p'), h('span', t('app.name'))),
      ov?.mock ? h('p', { class: 'mock-badge', title: t('app.mock.title') }, icon('flask', 14), h('span', t('app.mock'))) : null,
      h(
        'nav',
        { 'aria-label': t('app.nav') },
        h(
          'ul',
          { class: 'nav' },
          ROUTES.map((r) => h('li', h('a', { href: r.hash, class: ['nav-link', state.route === r.id && 'is-active'], 'aria-current': state.route === r.id ? 'page' : null }, icon(r.icon), h('span', t(`nav.${r.id}`)), r.id === 'keys' ? [windowMark(), requestsCount()] : null))),
        ),
      ),
      h(
        'div',
        { class: 'side-foot' },
        h('button', { type: 'button', class: 'side-btn', 'data-action': 'toggle-theme', 'aria-label': t(dark ? 'app.theme.toLight' : 'app.theme.toDark'), title: t(dark ? 'app.theme.toLight' : 'app.theme.toDark') }, icon(dark ? 'sun' : 'moon'), h('span', { class: 'side-btn-text' }, t(dark ? 'set.theme.light' : 'set.theme.dark'))),
        languagePicker('lang-side'),
        h('button', { type: 'button', class: 'side-btn', 'data-action': 'logout' }, icon('logout'), h('span', { class: 'side-btn-text' }, t('app.logout'))),
        ov ? h('p', { class: 'side-version mono' }, `v${ov.version}`) : null,
      ),
    ),
    h(
      'main',
      { id: 'main', class: 'main', tabindex: '-1' },
      lockLeft() > 0 ? h('p', { class: 'banner', role: 'status' }, icon('pause', 14), h('span', t('app.locked', { time: fmt.time(state.lockedUntil) }))) : null,
      state.offline ? h('p', { class: 'banner', role: 'status' }, icon('alert', 14), h('span', t('app.offline'))) : null,
      content,
    ),
  );
}

let renderQueued = false;
function render() {
  if (renderQueued) return;
  renderQueued = true;
  queueMicrotask(() => {
    renderQueued = false;
    renderNow();
  });
}

function renderNow() {
  const next = state.authed ? shell(nowSec()) : state.booting ? h('div', { class: 'boot' }) : loginScreen();
  const cur = app.firstElementChild;
  if (cur) morph(cur, next);
  else app.append(next);
  measureCharts();
  syncWindowClock();
  const hovered = app.querySelector('svg.chart');
  if (hovered && hovered.hoverIndex != null && !tooltip.hidden) chartHover(hovered, hovered.hoverIndex);
  syncLimitTip();
}

const resizeObs = new ResizeObserver(() => measureCharts());
function measureCharts() {
  let changed = false;
  app.querySelectorAll('[data-chart-host]').forEach((el) => {
    resizeObs.observe(el);
    const w = Math.floor(el.clientWidth);
    const name = el.getAttribute('data-chart-host');
    if (w > 0 && Math.abs((state.chartWidth[name] || 0) - w) > 2) {
      state.chartWidth[name] = w;
      changed = true;
    }
  });
  if (changed) render();
}

// ---------------------------------------------------------------- data

const FETCHERS = {
  overview: () => get('/api/overview'),
  settings: () => get('/api/settings'),
  accounts: () => get('/api/accounts'),
  keys: () => get('/api/keys'),
  pools: () => get('/api/pools'),
  enrollments: () => get('/api/enrollments'),
  // When the answer came is kept, so the time left counts down from it rather than from the
  // server's clock.
  keyWindow: () => get('/api/enrollments/window').then((w) => ({ ...w, received: Date.now() })),
  requests: () => get(`/api/requests?limit=${REQUESTS_FETCHED}`),
  ledger: () => fetchLedger(),
  ovSeries: () => get(`/api/usage/series?window=24h&group_by=key&metric=${state.ui.ovMetric}&tz_offset_min=${tzOffsetMin()}`),
  summary: () => {
    const u = state.ui.usage;
    return get(`/api/usage/summary?window=${u.window}&group_by=${u.group_by}&tz_offset_min=${tzOffsetMin()}`);
  },
  series: () => {
    const u = state.ui.usage;
    return get(`/api/usage/series?window=${u.window}&group_by=${u.group_by}&metric=${u.metric}&tz_offset_min=${tzOffsetMin()}`);
  },
};

// Minutes east of UTC, so usage buckets fall on local hours and midnights.
function tzOffsetMin() {
  return -new Date().getTimezoneOffset();
}

let inflight = null;
let pending = false;

async function refresh() {
  if (!state.authed) return;
  // During a lockout every call would be refused: the screen waits for its end.
  if (lockLeft() > 0) {
    render();
    return;
  }
  if (inflight) {
    pending = true;
    return inflight;
  }
  const route = state.route;
  const want = [...new Set([...NEEDS[route], ...ALWAYS])];
  const tag = `${state.ui.usage.window}|${state.ui.usage.group_by}|${state.ui.usage.metric}`;
  const slowTimer = setTimeout(() => {
    state.slow = true;
    render();
  }, 300);
  inflight = (async () => {
    const results = await Promise.allSettled(want.map((k) => FETCHERS[k]()));
    clearTimeout(slowTimer);
    state.slow = false;
    if (!state.authed) return;
    let offline = false;
    let firstErr = null;
    results.forEach((r, i) => {
      if (r.status === 'fulfilled') state.data[want[i]] = r.value;
      else if (r.reason?.code === 'network') offline = true;
      // A lockout has its own banner.
      else if (!isLockout(r.reason)) firstErr = firstErr || r.reason?.message;
    });
    if (route === 'usage') state.data.seriesFor = tag;
    state.offline = offline;
    state.fetchError = firstErr;
    render();
  })();
  try {
    await inflight;
  } finally {
    inflight = null;
    if (pending) {
      pending = false;
      refresh();
    }
  }
}

let timer = null;
function startPolling() {
  stopPolling();
  timer = setInterval(() => {
    if (!document.hidden) refresh();
    else render();
  }, REFRESH_MS);
}
function stopPolling() {
  if (timer) clearInterval(timer);
  timer = null;
}

document.addEventListener('visibilitychange', () => {
  if (!document.hidden && state.authed) refresh();
});

// ---------------------------------------------------------------- routing and auth

function routeFromHash() {
  const r = ROUTES.find((x) => x.hash === location.hash || x.aliases?.includes(location.hash)) || (location.hash === '' ? ROUTES[0] : null);
  return r ? r.id : 'overview';
}

window.addEventListener('hashchange', () => {
  const next = routeFromHash();
  if (next === state.route) return;
  state.route = next;
  hideTooltip();
  render();
  refresh();
  requestAnimationFrame(() => {
    document.getElementById('page-title')?.focus({ preventScroll: true });
    document.getElementById('main')?.scrollTo?.(0, 0);
    window.scrollTo(0, 0);
  });
});

function logout(message = null) {
  token.clear();
  state.authed = false;
  state.data = {};
  state.loginError = message;
  state.ui.settingsDraft = null;
  state.ui.rowErrors = {};
  state.ui.probeResult = null;
  stopPolling();
  hideTooltip();
  document.querySelectorAll('dialog').forEach((d) => d.close());
  render();
  requestAnimationFrame(() => document.getElementById('login-token')?.focus());
}

const LOGIN_REFUSED = () => t('login.refused');
const LOGIN_EXPIRED = () => t('login.expired');
const LOGIN_LOCKED = () => (lockLeft() > 0 ? t('login.locked', { time: fmt.time(state.lockedUntil) }) : t('login.lockOver'));

setUnauthorizedHandler(() => {
  if (state.authed) logout(LOGIN_EXPIRED);
});

async function signIn(value) {
  try {
    const ov = await get('/api/overview', { token: value });
    token.set(value);
    state.authed = true;
    state.loginError = null;
    state.data = { overview: ov };
    state.route = routeFromHash();
    render();
    startPolling();
    await refresh();
    requestAnimationFrame(() => document.getElementById('page-title')?.focus({ preventScroll: true }));
    return true;
  } catch (e) {
    state.loginError = e.status === 401 ? LOGIN_REFUSED : isLockout(e) ? LOGIN_LOCKED : () => serverMessage(e);
    render();
    requestAnimationFrame(() => {
      const el = document.getElementById('login-token');
      if (el) {
        el.focus();
        el.select();
      }
    });
    return false;
  }
}

// ---------------------------------------------------------------- events

app.addEventListener('submit', async (e) => {
  const form = e.target;
  if (form.id === 'login-form') {
    e.preventDefault();
    // While the address is locked out a token is not even sent: it could not be checked.
    if (lockLeft() > 0) {
      state.loginError = LOGIN_LOCKED;
      render();
      return;
    }
    const input = document.getElementById('login-token');
    const v = input.value.trim();
    if (!v) {
      state.loginError = () => t('login.empty');
      render();
      return;
    }
    const b = document.getElementById('login-submit');
    await busy(b, 'login.checking', () => signIn(v));
    // `busy` enables the button again; a lockout that came with the answer keeps it disabled.
    render();
  } else if (form.id === 'ledger-jump') {
    e.preventDefault();
    const ms = localInputMs(document.getElementById('ledger-before')?.value);
    if (Number.isNaN(ms)) return;
    if (ms !== state.ui.ledger.before) showLedgerBefore(ms);
  } else if (form.id === 'settings-form') {
    e.preventDefault();
    if (!state.ui.settingsDraft || state.ui.settingsBusy) return;
    const { body, error } = settingsChanges();
    if (error) {
      state.ui.settingsError = () => settingsChanges().error;
      render();
      return;
    }
    if (!Object.keys(body).length) return;
    state.ui.settingsBusy = true;
    state.ui.settingsError = null;
    render();
    try {
      state.data.settings = await patch('/api/settings', body);
      state.ui.settingsDraft = null;
      toast(t('set.saved'));
      // A change of the key request setting closes an open window.
      if ('key_requests' in body) delete state.data.keyWindow;
    } catch (err) {
      if (err.status !== 401) state.ui.settingsError = () => serverMessage(err);
    } finally {
      state.ui.settingsBusy = false;
      render();
    }
  }
});

app.addEventListener('click', (e) => {
  const el = e.target.closest('[data-action]');
  if (!el || el.disabled) return;
  const fn = ACTIONS[el.getAttribute('data-action')];
  if (fn) {
    e.preventDefault();
    fn(el.getAttribute('data-id'));
  }
});

app.addEventListener('change', (e) => {
  const el = e.target;
  const name = el.getAttribute('data-change');
  if (name && CHANGES[name]) CHANGES[name](el.value);
});

app.addEventListener('input', (e) => {
  const el = e.target;
  const which = el.getAttribute('data-input');
  if (!which) return;
  if (which === 'ledger-before') {
    // Kept so that a refresh does not put back the time shown before the owner typed.
    state.ui.ledger.draft = el.value;
    return;
  }
  const d = draftSettings();
  if (which === 'set-thr') d.switch_threshold = Number(el.value) / 100;
  else if (which === 'set-dist') d.distribute_sessions = el.value;
  else if (which === 'set-keyreq') d.key_requests = el.value;
  else if (which === 'set-url') d.public_url = el.value;
  else if (which === 'set-ttl') d.ttl_text = el.value;
  else if (which === 'set-ttl-unit') d.ttl_unit = el.value;
  else if (which === 'set-probe') d.quota_probe_secs = Number(el.value);
  else if (which === 'set-retention') d.retention_text = el.value;
  state.ui.settingsError = null;
  render();
});

// `toggle` does not bubble: it is caught on its way down to the <details>.
app.addEventListener(
  'toggle',
  (e) => {
    const name = e.target.getAttribute?.('data-disclosure');
    if (!name) return;
    if (e.target.open) state.ui.open.add(name);
    else state.ui.open.delete(name);
  },
  true,
);

app.addEventListener('pointermove', (e) => {
  const hit = e.target.closest?.('svg.chart .hit');
  if (!hit) return;
  chartHover(hit.ownerSVGElement, Number(hit.getAttribute('data-i')), e.clientX, e.clientY);
});

// The limits mark of a key: its tooltip shows while it is hovered or focused, and on a press
// for touch screens; Escape hides it.
app.addEventListener('pointerover', (e) => {
  const mark = e.target.closest?.('[data-limits]');
  if (mark) showLimits(mark);
});
app.addEventListener('pointerout', (e) => {
  const mark = e.target.closest?.('[data-limits]');
  if (mark && !mark.contains(e.relatedTarget) && mark !== document.activeElement) hideTooltip();
});
app.addEventListener('click', (e) => {
  const mark = e.target.closest?.('[data-limits]');
  if (mark) showLimits(mark);
});
app.addEventListener('focusin', (e) => {
  if (e.target.matches?.('[data-limits]')) showLimits(e.target);
});
app.addEventListener('focusout', (e) => {
  if (e.target.matches?.('[data-limits]') && limitTip != null) hideTooltip();
});
document.addEventListener('keydown', (e) => {
  if (e.key === 'Escape' && limitTip != null) hideTooltip();
});
app.addEventListener('pointerout', (e) => {
  const svgEl = e.target.closest?.('svg.chart');
  if (svgEl && !svgEl.contains(e.relatedTarget)) {
    svgEl.hoverIndex = null;
    hideTooltip();
  }
});
app.addEventListener('focusin', (e) => {
  if (e.target.matches?.('svg.chart')) chartHover(e.target, e.target.hoverIndex ?? e.target.chartData.totals.length - 1);
});
app.addEventListener('focusout', (e) => {
  if (e.target.matches?.('svg.chart')) {
    e.target.hoverIndex = null;
    hideTooltip();
  }
});
app.addEventListener('keydown', (e) => {
  const svgEl = e.target;
  if (!svgEl.matches?.('svg.chart')) return;
  const n = svgEl.chartData.totals.length;
  let i = svgEl.hoverIndex ?? n - 1;
  if (e.key === 'ArrowLeft') i = Math.max(0, i - 1);
  else if (e.key === 'ArrowRight') i = Math.min(n - 1, i + 1);
  else if (e.key === 'Home') i = 0;
  else if (e.key === 'End') i = n - 1;
  else if (e.key === 'Escape') {
    hideTooltip();
    return;
  } else return;
  e.preventDefault();
  chartHover(svgEl, i);
});
// A scroll moves the limits tooltip along with its mark while the mark is focused or hovered.
window.addEventListener('scroll', () => (limitTip != null ? syncLimitTip() : hideTooltip()), { passive: true });

// ---------------------------------------------------------------- start

const saved = token.get();
if (saved) {
  state.booting = true;
  render();
  signIn(saved).then((ok) => {
    state.booting = false;
    if (!ok) {
      token.clear();
      if (state.loginError === LOGIN_REFUSED) state.loginError = LOGIN_EXPIRED;
      render();
    }
  });
} else {
  render();
  requestAnimationFrame(() => document.getElementById('login-token')?.focus());
}
