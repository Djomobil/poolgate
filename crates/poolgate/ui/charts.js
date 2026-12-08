// Hand-drawn SVG charts: stacked columns over time and quota meters.

import { h, s } from './dom.js';
import { t, tn, fmt } from './i18n.js';

// Categorical slots in fixed order (validated palette); CSS maps --series-N per theme.
export const SERIES_SLOTS = 8;
const OTHER = '__other__';

// Colour follows the entity: once a group has a slot it keeps it for the whole session.
const slotMaps = new Map();

export function slotFor(dimension, group) {
  if (group === OTHER) return 'other';
  let m = slotMaps.get(dimension);
  if (!m) {
    m = new Map();
    slotMaps.set(dimension, m);
  }
  if (!m.has(group)) {
    const used = new Set(m.values());
    let slot = null;
    for (let i = 1; i <= SERIES_SLOTS; i++) {
      if (!used.has(i)) {
        slot = i;
        break;
      }
    }
    // With every slot taken the group is drawn under "Other" and may get a slot later.
    if (slot == null) return 'other';
    m.set(group, slot);
  }
  return m.get(group);
}

// Slot already given to a group, or null.
export function peekSlot(dimension, group) {
  const v = slotMaps.get(dimension)?.get(group);
  return typeof v === 'number' ? v : null;
}

// Keeps the 7 largest groups when there are more than 8 and folds the rest into "Other".
// Slots are given in order of stable group id so the first render is deterministic.
export function foldGroups(dimension, groups) {
  const sorted = [...groups].sort((a, b) => (a.group < b.group ? -1 : a.group > b.group ? 1 : 0));
  for (const g of sorted) {
    const m = slotMaps.get(dimension);
    if (!m || !m.has(g.group)) {
      if (!m || m.size < SERIES_SLOTS) slotFor(dimension, g.group);
    }
  }
  const withTotal = groups.map((g) => ({ ...g, total: g.points.reduce((a, b) => a + b, 0) }));
  let kept = withTotal;
  let other = null;
  const hasSlot = (g) => typeof slotFor(dimension, g.group) === 'number';
  if (withTotal.length > SERIES_SLOTS || withTotal.some((g) => !hasSlot(g))) {
    const ranked = [...withTotal].sort((a, b) => b.total - a.total);
    kept = ranked.filter((g) => hasSlot(g)).slice(0, SERIES_SLOTS - 1);
    const keptSet = new Set(kept.map((g) => g.group));
    const rest = withTotal.filter((g) => !keptSet.has(g.group));
    if (rest.length) {
      const n = rest[0].points.length;
      const pts = Array.from({ length: n }, (_, i) => rest.reduce((a, g) => a + (g.points[i] ?? 0), 0));
      other = { group: OTHER, label: t('common.others'), points: pts, total: pts.reduce((a, b) => a + b, 0) };
    } else {
      kept = withTotal;
    }
  }
  kept.sort((a, b) => {
    const sa = slotFor(dimension, a.group);
    const sb = slotFor(dimension, b.group);
    return sa - sb;
  });
  return other ? [...kept, other] : kept;
}

function niceStep(max, ticks) {
  const raw = max / ticks;
  const mag = Math.pow(10, Math.floor(Math.log10(raw)));
  const n = raw / mag;
  const step = n <= 1 ? 1 : n <= 2 ? 2 : n <= 2.5 ? 2.5 : n <= 5 ? 5 : 10;
  return step * mag;
}

function columnPath(x, y, w, hgt, r) {
  const rr = Math.min(r, w / 2, hgt);
  return `M${x},${y + hgt}V${y + rr}Q${x},${y} ${x + rr},${y}H${x + w - rr}Q${x + w},${y} ${x + w},${y + rr}V${y + hgt}Z`;
}

const MIN = 60000;
const HOUR = 60 * MIN;
const DAY = 24 * HOUR;
const TICK_STEPS = [5 * MIN, 10 * MIN, 15 * MIN, 30 * MIN, HOUR, 2 * HOUR, 3 * HOUR, 6 * HOUR, 12 * HOUR, DAY, 2 * DAY, 7 * DAY];

// Local wall-clock instants that are whole multiples of `step` (minutes and hours counted from
// local midnight, days from local midnight too), between `from` and `to`.
function cleanTicks(from, to, step) {
  const out = [];
  const d = new Date(from);
  d.setSeconds(0, 0);
  if (step >= DAY) d.setHours(0, 0);
  else if (step >= HOUR) d.setHours(d.getHours() - (d.getHours() % (step / HOUR)), 0);
  else d.setMinutes(d.getMinutes() - (d.getMinutes() % (step / MIN)));
  const days = step / DAY;
  while (d.getTime() <= to) {
    if (d.getTime() >= from) out.push(d.getTime());
    // Calendar arithmetic keeps ticks on local midnights and hours across DST changes.
    if (step >= DAY) d.setDate(d.getDate() + days);
    else if (step >= HOUR) d.setHours(d.getHours() + step / HOUR);
    else d.setMinutes(d.getMinutes() + step / MIN);
  }
  return out;
}

function tickLabel(ms, step) {
  if (step >= DAY) return fmt.day(ms);
  const d = new Date(ms);
  return d.getHours() === 0 && d.getMinutes() === 0 ? fmt.day(ms) : fmt.hm(ms);
}

// Stacked columns. `series` is a UsageSeries; `dimension` names the grouping so colours stay
// attached to their entity. Returns a figure with the chart, a legend and an accessible summary.
export function stackedColumns({ series, dimension, width, height = 220, metric, emptyLabel = t('usage.noValue') }) {
  const groups = foldGroups(dimension, series.groups || []);
  const n = groups[0]?.points.length ?? 0;
  const bucketMs = series.bucket_secs * 1000;
  const totals = Array.from({ length: n }, (_, i) => groups.reduce((a, g) => a + (g.points[i] ?? 0), 0));
  const max = Math.max(0, ...totals);
  const fmtV = metric === 'requests' ? fmt.int : fmt.compact;

  const padL = 48;
  const padR = 8;
  const padT = 10;
  const axisH = 26;
  const plotW = Math.max(120, width - padL - padR);
  const plotH = height - padT - axisH;

  const step = max > 0 ? niceStep(max, 4) : 1;
  const top = max > 0 ? Math.ceil(max / step) * step : 4;
  const y = (v) => padT + plotH - (v / top) * plotH;

  const root = s('svg', {
    class: 'chart',
    width,
    height,
    viewBox: `0 0 ${width} ${height}`,
    role: 'img',
    tabindex: n ? '0' : null,
    'aria-label': tn('chart.aria', n),
    'data-chart': 'columns',
  });

  const grid = s('g', { class: 'chart-grid' });
  for (let v = 0; v <= (max > 0 ? top + 1e-9 : 0); v += step) {
    const yy = Math.round(y(v)) + 0.5;
    grid.append(
      s('line', { x1: padL, x2: padL + plotW, y1: yy, y2: yy, class: v === 0 ? 'baseline' : 'gridline' }),
      s('text', { x: padL - 8, y: yy, class: 'tick', 'text-anchor': 'end', 'dominant-baseline': 'middle' }, max > 0 ? fmtV(v) : v === 0 ? '0' : ''),
    );
  }
  root.append(grid);

  const slotW = n ? plotW / n : plotW;
  const barW = Math.max(2, Math.min(24, slotW * 0.66));
  const spanMs = n * bucketMs;
  const endMs = series.start_ms + spanMs;
  // The axis is continuous time: labels sit on round local times wherever they fall, so they
  // read cleanly even when bucket edges are not on the hour.
  const maxLabels = Math.max(2, Math.floor(plotW / 64));
  const tickStep = TICK_STEPS.find((st) => st >= bucketMs && spanMs / st <= maxLabels) ?? TICK_STEPS[TICK_STEPS.length - 1];
  const xAt = (ms) => padL + ((ms - series.start_ms) / spanMs) * plotW;
  const axis = s('g', { class: 'chart-axis' });
  if (n) {
    for (const tk of cleanTicks(series.start_ms, endMs, tickStep)) {
      const x = Math.round(xAt(tk)) + 0.5;
      // Labels too close to the plot edges would be clipped.
      if (x < padL + 14 || x > padL + plotW - 14) continue;
      axis.append(
        s('line', { class: 'axis-tick', x1: x, x2: x, y1: padT + plotH, y2: padT + plotH + 4 }),
        s('text', { x, y: height - 8, class: 'tick', 'text-anchor': 'middle' }, tickLabel(tk, tickStep)),
      );
    }
  }
  root.append(axis);

  const bars = s('g', { class: 'chart-bars' });
  const hits = s('g', { class: 'chart-hits' });
  for (let i = 0; i < n; i++) {
    const x = padL + i * slotW + (slotW - barW) / 2;
    let acc = 0;
    const visible = groups.filter((g) => (g.points[i] ?? 0) > 0);
    visible.forEach((g, j) => {
      const v = g.points[i];
      const y0 = y(acc);
      const y1 = y(acc + v);
      acc += v;
      const isTop = j === visible.length - 1;
      const gap = j === 0 ? 0 : 2;
      const hh = Math.max(1, y0 - y1 - gap);
      const yy = y0 - gap - hh;
      const slot = slotFor(dimension, g.group);
      const cls = `seg series-${slot}`;
      bars.append(
        isTop
          ? s('path', { d: columnPath(x, yy, barW, hh, 4), class: cls })
          : s('rect', { x, y: yy, width: barW, height: hh, class: cls }),
      );
    });
    hits.append(s('rect', { x: padL + i * slotW, y: padT, width: slotW, height: plotH, class: 'hit', 'data-i': i }));
  }
  root.append(bars, s('line', { class: 'cursor', x1: 0, x2: 0, y1: padT, y2: padT + plotH, visibility: 'hidden' }), hits);

  // Data read by the tooltip handler; labels are rendered through textContent there.
  root.chartData = { groups, totals, start: series.start_ms, bucketMs, metric, slotW, padL, padT, plotH, dimension, emptyLabel };

  const legend = h(
    'ul',
    { class: 'legend' },
    groups.map((g) =>
      h(
        'li',
        { 'data-key': g.group },
        s('svg', { width: 10, height: 10, 'aria-hidden': 'true', class: 'swatch' }, s('rect', { width: 10, height: 10, rx: 2, class: `series-${slotFor(dimension, g.group)}` })),
        h('span', { class: 'legend-label', title: g.label || emptyLabel }, g.label || emptyLabel),
        h('span', { class: 'legend-value num' }, fmtV(g.total)),
      ),
    ),
  );

  if (!n || max === 0) {
    return h('figure', { class: 'chart-figure is-empty' }, h('div', { class: 'chart-wrap' }, root, h('p', { class: 'chart-empty' }, t('chart.empty'))));
  }
  return h('figure', { class: 'chart-figure' }, h('div', { class: 'chart-wrap' }, root), legend);
}

// Fills the shared tooltip for bucket `i` of a columns chart.
export function columnsTooltip(svgEl, i) {
  const d = svgEl.chartData;
  if (!d || i < 0 || i >= d.totals.length) return null;
  const start = d.start + i * d.bucketMs;
  const end = start + d.bucketMs;
  const fmtV = fmt.int;
  const rows = d.groups
    .map((g) => ({ g, v: g.points[i] ?? 0 }))
    .filter((r) => r.v > 0)
    .reverse();
  const body = h(
    'div',
    h('div', { class: 'tt-title' }, `${fmt.dayHm(start)} – ${new Date(start).toDateString() === new Date(end).toDateString() ? fmt.hm(end) : fmt.dayHm(end)}`),
    h('div', { class: 'tt-row tt-total' }, h('strong', { class: 'num' }, fmtV(d.totals[i])), h('span', t('chart.total'))),
    rows.map((r) =>
      h(
        'div',
        { class: 'tt-row' },
        s('svg', { width: 12, height: 4, 'aria-hidden': 'true' }, s('rect', { width: 12, height: 3, rx: 1.5, class: `series-${slotFor(d.dimension, r.g.group)}` })),
        h('strong', { class: 'num' }, fmtV(r.v)),
        h('span', { class: 'tt-label' }, r.g.label || d.emptyLabel),
      ),
    ),
  );
  return { body, x: d.padL + i * d.slotW + d.slotW / 2 };
}

// Quota meter: utilization bar with a threshold mark. Severity rides on the fill and on the text.
// `valueText` and `ariaLabel` replace the percentage shown and read out, for a meter of money
// rather than of quota; `foot` replaces the reset line.
export function meter({ label, utilization, resetsAt, threshold, now, valueText = null, ariaLabel = null, foot = null }) {
  const known = utilization != null && isFinite(utilization);
  const u = known ? Math.max(0, utilization) : 0;
  const level = !known ? 'unknown' : u >= 1 ? 'critical' : u >= threshold ? 'warning' : 'ok';
  const w = Math.min(1, u) * 100;
  const thr = Math.min(1, Math.max(0, threshold)) * 100;
  return h(
    'div',
    { class: ['meter', `meter-${level}`] },
    h(
      'div',
      { class: 'meter-head' },
      h('span', { class: 'meter-label' }, label),
      h(
        'span',
        { class: 'meter-value num' },
        level === 'warning' || level === 'critical' ? s('svg', { class: 'icon', width: 12, height: 12, viewBox: '0 0 24 24', 'aria-hidden': 'true' }, s('path', { d: 'M12 4l9 16H3l9-16zM12 10v4.5M12 17.2v.3' })) : null,
        valueText ?? (known ? fmt.pct(u) : t('meter.unknown')),
      ),
    ),
    s(
      'svg',
      {
        class: 'meter-bar',
        viewBox: '0 0 100 8',
        preserveAspectRatio: 'none',
        role: 'meter',
        'aria-label': ariaLabel ?? t('meter.aria', { label, pct: known ? fmt.pct(u) : t('common.unknown'), thr: fmt.pct(threshold) }),
        'aria-valuemin': '0',
        'aria-valuemax': '100',
        'aria-valuenow': known ? String(Math.round(u * 100)) : null,
      },
      s('rect', { class: 'meter-track', x: 0, y: 0, width: 100, height: 8, rx: 4 }),
      w > 0 ? s('rect', { class: 'meter-fill', x: 0, y: 0, width: Math.max(w, 2), height: 8, rx: 4 }) : null,
      s('line', { class: 'meter-thr', x1: thr, x2: thr, y1: -1, y2: 9, 'vector-effect': 'non-scaling-stroke' }),
    ),
    foot != null
      ? h('div', { class: 'meter-foot' }, h('span', foot))
      : resetsAt === undefined
        ? null
        : h('div', { class: 'meter-foot' }, h('span', resetsAt ? t('meter.reset', { when: fmt.until(resetsAt, now) }) : ' ')),
  );
}

// Stand-in for a meter whose window does not exist on this plan. It keeps the meter's
// height so a card does not move when the window is learned.
export function meterAbsent({ label, text, title, foot = false }) {
  return h(
    'div',
    { class: ['meter', 'meter-absent'], title },
    h('div', { class: 'meter-head' }, h('span', { class: 'meter-label' }, label), h('span', { class: 'meter-value' }, text)),
    s('svg', { class: 'meter-bar', viewBox: '0 0 100 8', preserveAspectRatio: 'none', 'aria-hidden': 'true' }, s('rect', { class: 'meter-track', x: 0, y: 0, width: 100, height: 8, rx: 4 })),
    foot ? h('div', { class: 'meter-foot' }, h('span', ' ')) : null,
  );
}
