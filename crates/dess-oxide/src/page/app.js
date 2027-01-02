// The page: three views drawn from the service's JSON. TEXT (text.json) is
// put in front of this file by the server.
{
const $ = id => document.getElementById(id);
const LANG = document.documentElement.lang;
const LOCALE = LANG === 'nl' ? 'nl-NL' : 'en-GB';
const QUARTER = 900, HOUR = 3600;

// ---- Text and numbers

const esc = s => String(s).replace(/[&<>"']/g, c => `&#${c.charCodeAt(0)};`);
const t = (key, values = {}) =>
  TEXT[key][LANG].replace(/\{(\w+)\}/g, (all, name) => values[name] ?? all);
const num = (v, digits = 1) =>
  (Object.is(Math.round(v * 10 ** digits), -0) ? 0 : v)
    .toLocaleString(LOCALE, { minimumFractionDigits: digits, maximumFractionDigits: digits });
const eur = (v, digits = 2) =>
  (v < -0.5 / 10 ** digits ? '−' : '') + (LANG === 'nl' ? '€\u00a0' : '€') + num(Math.abs(v), digits);
const kw = v => num(Math.abs(v)) + '\u00a0kW';
const kwh = v => num(v, Math.abs(v) < 100 ? 1 : 0) + '\u00a0kWh';
const percent = v => num(v, 0) + (LANG === 'nl' ? ' %' : '%');
const lower = s => s.charAt(0).toLowerCase() + s.slice(1);
const upper = s => s.charAt(0).toUpperCase() + s.slice(1);

let zone = 'Europe/Amsterdam';
const formats = {};
const when = (time, options, tz = zone) => {
  const key = tz + JSON.stringify(options);
  formats[key] ??= new Intl.DateTimeFormat(LOCALE, { timeZone: tz, ...options });
  return formats[key].format(time * 1000);
};
const clock = time => when(time, { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
const weekday = time => when(time, { weekday: 'short' });
const dayClock = time => `${weekday(time)} ${clock(time)}`;
// The end of a period: midnight is the day before's 24:00.
const endClock = time => clock(time) === '00:00' ? `${weekday(time - 1)} 24:00` : dayClock(time);
const hourOf = time => +clock(time).slice(0, 2);
// Local dates as YYYY-MM-DD.
const dateOf = time => {
  const key = 'date' + zone;
  formats[key] ??= new Intl.DateTimeFormat('sv-SE', { timeZone: zone });
  return formats[key].format(time * 1000);
};
const noon = date => Date.parse(date + 'T12:00Z') / 1000;
const addDays = (date, days) => new Date((noon(date) + days * 86400) * 1000).toISOString().slice(0, 10);
const dateText = (date, options) => when(noon(date), options, 'UTC');
const shortDate = date => dateText(date, { day: 'numeric', month: 'short' });

for (const e of document.querySelectorAll('[data-t]')) e.textContent = t(e.dataset.t);
for (const e of document.querySelectorAll('[data-label]')) e.setAttribute('aria-label', t(e.dataset.label));
$('now-chart').setAttribute('aria-label', t('plan_title'));

// ---- State

let state = null, timeline = null, days = null, system = null;
let offline = false;
let range = 'day', end = null, metric = 'cost', parents = [];
let quarters = null; // the day or 24 hours shown in the history

const ICONS = {
  auto: '<circle cx="12" cy="12" r="11" fill="currentColor" stroke="none"/><path stroke="var(--bg)" stroke-width="2.6" d="m6.8 12.2 3.4 3.4 7-7.3"/>',
  manual: '<path d="M7.5 13V5a1.6 1.6 0 0 1 3.2 0v5-7a1.6 1.6 0 0 1 3.2 0v7-5a1.6 1.6 0 0 1 3.2 0v6-3a1.6 1.6 0 0 1 3.2 0v6a7.7 7.7 0 0 1-13.9 4.6L2.5 13a1.8 1.8 0 0 1 2.8-2.2L7.5 13Z"/>',
  paused: '<path d="M10.3 4a2 2 0 0 1 3.4 0l8 14a2 2 0 0 1-1.7 3H4a2 2 0 0 1-1.7-3ZM12 9v5m0 3v.2"/>',
  off: '<path d="M12 2v10M6.5 5a9 9 0 1 0 11 0"/>',
  outage: '<path d="M8 3v5m8-5v5M5 8h14v2a7 7 0 0 1-14 0ZM12 17v5"/>',
};
const MODES = ['hold', 'charge', 'discharge', 'self_consumption'];
const METRICS = { cost: 'in', saved: 'ok', house: 'house', pv: 'solar', import: 'in', export: 'in' };
const MONEY = ['cost', 'saved'];
// What the cost is made of: bought less sold.
const BILL = ['bought', 'sold'];
const RANGE_DAYS = { week: 7, month: 30 };

const get = async path => {
  const response = await fetch(path, { cache: 'no-store', signal: globalThis.AbortSignal?.timeout?.(15000) });
  if (!response.ok) throw new Error(`${path}: ${response.status}`);
  return response.json();
};
const post = async (path, fields) => {
  try {
    const response = await fetch(path, { method: 'POST', body: new URLSearchParams(fields) });
    if (!response.ok) throw new Error(`${path}: ${response.status}`);
    failed = false;
  } catch (error) {
    console.error(error);
    failed = true;
  }
  await refresh(true);
};
let failed = false;

// ---- Charts

// What the battery does; under 100 W it's the inverters' own draw.
// Discharging is for the house alone ('own') unless a real part goes to the
// grid ('out'). The plan moves energy in steps of 400 W over a quarter hour,
// so up to there an export is rounding.
// Charging is from surplus solar ('solar') unless most of it is bought ('in').
const bought = ({ battery, grid }) => Math.max(0, Math.min(battery, grid));
const action = s => s.battery > 0.1 ? (bought(s) > s.battery / 2 ? 'in' : 'solar')
  : s.battery >= -0.1 ? 'idle' : s.grid < -0.4 ? 'out' : 'own';
const ACTION_KEY = { solar: 'key_store', in: 'key_buy', own: 'key_own', out: 'key_export', idle: 'key_idle' };
const READ_KEY = { solar: 'read_store', in: 'read_buy', own: 'read_own', out: 'read_export' };
const USE_KEY = { solar: 'hero_store', in: 'hero_buy', own: 'hero_own', out: 'hero_export' };
const DIRECTION = { solar: 1, in: 1, own: -1, out: -1, idle: 0 };
// What the battery's energy is worth in a slot, €/kWh: bought energy and what
// the house doesn't have to buy at the purchase price, solar power that isn't
// sold and what's exported at the export price.
const worth = s => {
  const does = action(s);
  if (DIRECTION[does] < 0) return does === 'out' ? s.sell : s.buy;
  const share = bought(s) / s.battery;
  return share * s.buy + (1 - share) * s.sell;
};

const swatch = (color, key) => `<span><i style="background:var(--${color})"></i>${t(key)}</span>`;
const actionKey = () => swatch('solar', 'key_store') + swatch('in', 'key_buy') + swatch('own', 'key_own') + swatch('out', 'key_export') + swatch('idle', 'key_idle');
const separatePrice = s => s.buy != null && s.sell != null && Math.abs(s.buy - s.sell) > 0.0005;
// Where power comes from and where it goes: [name, colour, kW]. What's left
// over is the inverters' own use and their losses. Recorded quarters have
// both directions of the grid, as both can occur in one.
const trade = s => [s.import ?? Math.max(0, s.grid), s.export ?? Math.max(0, -s.grid)];
function flowsOf(s) {
  const [bought, sold] = trade(s);
  const from = [['solar', 'solar', Math.max(0, s.pv)], ['battery', 'own', Math.max(0, -s.battery)], ['grid', 'in', bought]];
  const to = [['house', 'house', Math.max(0, s.house)], ['battery', 'own', Math.max(0, s.battery)], ['grid', 'in', sold]];
  const sum = side => side.reduce((total, [, , power]) => total + power, 0);
  to.push(['loss', 'idle', Math.max(0, sum(from) - sum(to))]);
  return { from, to };
}
const endName = name => t('end_' + name);
// What the grid's part of a quarter hour costs and brings in, €. At a
// negative price buying brings money in and selling costs it.
function money(s) {
  if (s.buy == null || s.sell == null) return null;
  const [bought, sold] = trade(s);
  const amounts = [bought * s.buy / 4, -sold * s.sell / 4];
  return {
    paid: amounts.reduce((sum, v) => sum + Math.max(0, v), 0),
    received: amounts.reduce((sum, v) => sum + Math.max(0, -v), 0),
  };
}

const lineKey = (key, style = '') => `<span><svg width="18" height="8" aria-hidden="true"><path d="M0 4h18" stroke="var(--ink)" stroke-width="2" ${style}/></svg>${t(key)}</span>`;
const priceKey = slots => `<span>${t('key_height')}</span>` + (slots.some(separatePrice) ? lineKey('key_sell') : '');

// About `count` round values within [low, high].
const ticks = (low, high, count) => {
  const raw = (high - low) / count, scale = 10 ** Math.floor(Math.log10(raw));
  const step = [1, 2, 5, 10].map(k => k * scale).find(s => s >= raw * 0.75);
  const out = [];
  for (let k = Math.ceil(low / step - 1e-9); k * step <= high + 1e-9; k++) out.push(k * step);
  return { values: out, digits: Math.max(0, -Math.floor(Math.log10(step) + 1e-9)) };
};
const tickText = (v, digits) => (v < -1e-9 ? '−' : '') + num(Math.abs(v), digits);

// Reading a chart: point at it, or tap or drag on a touch screen, and the box
// below shows that moment. The arrow keys do the same from the keyboard.
function readable(svg, read, count, first, { pick, show, open, label }) {
  if (!read.children.length) {
    read.innerHTML = '<div></div><button class="link" hidden></button>';
  }
  const [value, detail] = read.children;
  detail.hidden = !open;
  detail.textContent = label || '';
  svg.setAttribute('aria-valuemin', 0);
  svg.setAttribute('aria-valuemax', count - 1);
  const set = (i, pointing = true) => {
    i = Math.max(0, Math.min(count - 1, i));
    if (svg.reading === i && svg.pointing === pointing) return;
    svg.reading = i;
    svg.pointing = pointing;
    const text = show(i, pointing);
    if (value.innerHTML !== text) value.innerHTML = text;
    svg.setAttribute('aria-valuenow', i);
    svg.setAttribute('aria-valuetext', value.textContent);
  };
  // Without a button that acts on the reading, it ends when you stop pointing.
  const rest = open ? null : () => set(first, false);
  const reading = svg.pointing || open ? svg.reading : null;
  svg.reading = null;
  set(reading ?? first, reading != null);
  detail.onclick = open ? () => open(svg.reading) : null;
  svg.style.cursor = open ? 'pointer' : 'crosshair';
  svg.onpointerdown = e => {
    if (e.pointerType === 'mouse') set(pick(e));
  };
  svg.onpointermove = e => {
    if (e.pointerType === 'mouse' || Math.abs(e.movementX) > Math.abs(e.movementY)) set(pick(e));
  };
  svg.onpointerup = e => {
    set(pick(e));
    // A tap elsewhere ends the reading.
    if (e.pointerType !== 'mouse') svg.focus({ preventScroll: true });
  };
  svg.onpointerleave = e => { if (e.pointerType === 'mouse') rest?.(); };
  svg.onblur = rest;
  svg.onclick = open ? e => {
    if (e.pointerType === 'mouse' || (!e.pointerType && matchMedia('(hover: hover)').matches)) open(pick(e));
  } : null;
  svg.onkeydown = e => {
    const keys = { ArrowRight: 1, ArrowUp: 1, ArrowLeft: -1, ArrowDown: -1, Home: -count, End: count };
    if (Object.hasOwn(keys, e.key)) {
      e.preventDefault();
      set(svg.reading + keys[e.key]);
    } else if (e.key === 'Enter' && open) open(svg.reading);
  };
}

// Quarter hours. For the plan: the price as bars in the colour of what the
// battery does, its charge, and then the powers; for the history the powers
// first and the prices as lines. `head` is the powers' heading, laid over the
// room left for it. `shades` are [from, to, label].
let unit = 'kw';
function drawQuarters(svg, read, slots, { now = 0, compare, shades = [] }) {
  const width = svg.clientWidth;
  if (!width) return;
  const small = width < 600, L = 46, R = width - 4;
  const first = slots[0].t, last = slots.at(-1).t + QUARTER;
  const x = time => L + (time - first) / (last - first) * (R - L);
  const barWidth = x(first + QUARTER) - L;
  const head = svg.parentElement.querySelector('.power-head'), powerFirst = !now;
  const priceHeight = powerFirst ? (small ? 80 : 96) : small ? 114 : 150, socHeight = small ? 62 : 76, powerHeight = small ? 180 : 220, gap = 34;
  drawPowerHead(head, slots, compare);
  let top = 22, y = top, out = '';
  const grid = (at, text) =>
    `<line x1="${L}" x2="${R}" y1="${at}" y2="${at}" stroke="var(--line)"/><text x="${L - 8}" y="${at + 4}" text-anchor="end">${text}</text>`;
  const title = (at, key) => `<text class="pl" x="${L}" y="${at}">${t(key)}</text>`;
  // Whether nothing was recorded just before slot i.
  const gapBefore = i => i > 0 && slots[i].t - slots[i - 1].t > QUARTER;
  // A path with a gap wherever there's no value.
  const path = (value, py, style, stepped) => {
    let d = '', up = true;
    for (const [i, s] of slots.entries()) {
      const v = value(s);
      up ||= gapBefore(i);
      if (v == null) { up = true; continue; }
      d += stepped
        ? `${up ? 'M' : 'L'}${x(s.t)} ${py(v)}H${x(s.t + QUARTER)}`
        : `${up ? 'M' : 'L'}${x(s.t + QUARTER / 2)} ${py(v)}`;
      up = false;
    }
    return `<path d="${d}" fill="none" stroke-linejoin="round" ${style}/>`;
  };

  // Above the line where power comes from, below it where it goes; or what the
  // grid costs and brings in.
  const drawPower = () => {
    head.style.top = y + 'px';
    y += head.offsetHeight + 8;
    const from = y, euros = unit === 'eur';
    const sides = slots.map(s => {
      if (s.faded) return [[], []];
      if (!euros) { const { from, to } = flowsOf(s); return [from, to]; }
      const m = money(s);
      return m ? [[['paid', 'in', m.paid]], [['received', 'ok', m.received]]] : [[], []];
    });
    const sum = side => side.reduce((total, [, , v]) => total + v, 0);
    const forecasts = compare && !euros;
    const extent = (side, key) => Math.max(euros ? 0.02 : 0.5, ...sides.map(pair => sum(pair[side])), ...(forecasts ? slots.map(s => s[key] ?? 0) : []));
    const up = extent(0, 'pv_forecast'), down = extent(1, 'house_forecast');
    const zero = y + powerHeight * up / (up + down), powerY = v => zero - v / (up + down) * powerHeight;
    const scale = ticks(0, Math.max(up, down), 2);
    for (const v of scale.values) {
      if (v > 0 && v <= up) out += grid(powerY(v), num(v, scale.digits));
      if (v > 0 && v <= down) out += grid(powerY(-v), num(v, scale.digits));
    }
    sides.forEach((pair, i) => pair.forEach((side, below) => {
      let at = 0;
      for (const [, color, v] of side) {
        const size = v / (up + down) * powerHeight;
        if (size < 0.4) continue;
        out += `<rect x="${x(slots[i].t)}" y="${below ? zero + at : zero - at - size}" width="${Math.max(barWidth - between, 0.8)}" height="${size}" fill="var(--${color})" opacity="${slots[i].planned ? 0.55 : 1}"/>`;
        at += size;
      }
    }));
    if (forecasts) for (const [key, side] of [['pv_forecast', 1], ['house_forecast', -1]])
      out += path(s => s[key] == null ? null : side * s[key], powerY, 'stroke="var(--ink)" stroke-width="1.5" stroke-dasharray="4 3"');
    out += `<line x1="${L}" x2="${R}" y1="${zero}" y2="${zero}" stroke="var(--ink)"/><text x="${L - 8}" y="${zero + 4}" text-anchor="end">0</text>`;
    y += powerHeight;
    if (!euros) out += [[from + 10, 'side_from'], [y - 1, 'side_to']].map(([at, key]) =>
      `<text class="pl" x="${L - 6}" y="${at}" text-anchor="end">${t(key)}</text>`).join('');
  };
  const between = barWidth > 4 ? 1.2 : barWidth > 2.4 ? 0.5 : 0;
  if (powerFirst) {
    top = y = 0;
    drawPower();
    top = head.offsetHeight + 8;
    y += gap;
  }

  const prices = slots.flatMap(s => [s.buy, s.sell]).filter(v => v != null);
  const high = Math.max(0.1, ...prices) * 1.04, low = Math.min(0, ...prices) * 1.04;
  const priceTop = y;
  const priceY = v => priceTop + priceHeight - (v - low) / (high - low) * priceHeight;
  // "now" near the left edge would run into the unit.
  const unitRight = now >= first && x(now) - L < 100;
  out += `<text class="pl" x="${unitRight ? R : L}" y="${y - 10}" text-anchor="${unitRight ? 'end' : 'start'}">${t('chart_price')}</text>`;
  const lines = [[s => s.buy, 'stroke="var(--ink)" stroke-width="2"', 'key_price'], [s => s.sell, 'stroke="var(--ink)" stroke-width="1.5" stroke-dasharray="3 2"', 'key_sell']];
  if (powerFirst && slots.some(separatePrice)) {
    let at = L + 12 + t('chart_price').length * 7.5;
    for (const [, style, key] of lines) {
      out += `<path d="M${at} ${y - 14}h18" ${style}/><text x="${at + 23}" y="${y - 10}">${t(key)}</text>`;
      at += 38 + t(key).length * 7;
    }
  }
  const scale = ticks(low, high, 4);
  for (const v of scale.values) out += grid(priceY(v), tickText(v, scale.digits));
  // During a manual override there is a price, but no applicable plan.
  if (slots.some(s => s.faded)) out += `<defs><pattern id="manual-price" width="5" height="5" patternUnits="userSpaceOnUse">
    <path d="M0 5L5 0" stroke="var(--mut)" stroke-width="2"/></pattern></defs>`;
  if (powerFirst) out += path(lines[0][0], priceY, lines[0][1], true);
  else for (const s of slots) {
    if (s.buy == null) continue;
    const from = priceY(Math.max(s.buy, 0)), to = priceY(Math.min(s.buy, 0));
    const fill = s.faded ? 'url(#manual-price)' : `var(--${action(s)})`;
    out += `<rect x="${x(s.t)}" y="${from}" width="${Math.max(barWidth - between, 0.8)}" height="${Math.max(to - from, 1)}" fill="${fill}" opacity="${s.estimated ? 0.45 : 1}"/>`;
  }
  if (slots.some(separatePrice)) out += path(s => s.sell, priceY, powerFirst ? lines[1][1] : 'stroke="var(--ink)" stroke-width="1.5"', true);
  const estimated = slots.find(s => s.estimated);
  if (estimated) {
    const at = x(estimated.t);
    out += `<line x1="${at}" x2="${at}" y1="${top - 4}" y2="${y + priceHeight}" stroke="var(--ink)" stroke-width="2" stroke-dasharray="3 3"/>`;
  }
  y += priceHeight + gap;

  const socTop = y;
  const socY = v => socTop + socHeight - v / 100 * socHeight;
  out += title(y - 10, 'chart_battery') + grid(socY(0), '0') + grid(socY(100), '100%');
  // One area per run of slots with a known charge.
  let run = [];
  const area = () => {
    if (run.length) {
      const points = run.map(s => `${x(s.t + QUARTER)},${socY(s.soc)}`).join(' ');
      const from = x(run[0].t), to = x(run.at(-1).t + QUARTER);
      out += `<polygon points="${from},${socY(0)} ${from},${socY(run[0].soc)} ${points} ${to},${socY(0)}" fill="var(--idle)" opacity=".45"/><polyline points="${from},${socY(run[0].soc)} ${points}" fill="none" stroke="var(--ink)" stroke-width="2"/>`;
    }
    run = [];
  };
  slots.forEach((s, i) => {
    if (s.faded || s.soc == null || gapBefore(i)) area();
    if (!s.faded && s.soc != null) run.push(s);
  });
  area();
  y += socHeight;

  if (!powerFirst) {
    y += 14;
    drawPower();
  }

  const perLabel = (last - first) / HOUR / ((R - L) / 46);
  const every = perLabel > 6 ? 12 : perLabel > 3 ? 6 : 3;
  for (const s of slots) {
    const hour = hourOf(s.t), at = x(s.t);
    if (!clock(s.t).endsWith(':00') || hour % every || at > R - 18 || at < L) continue;
    out += `<line x1="${at}" x2="${at}" y1="${y}" y2="${y + 5}" stroke="var(--mut)"/><text x="${at}" y="${y + 19}" text-anchor="middle" ${hour ? '' : 'class="pl"'}>${hour ? clock(s.t) : weekday(s.t)}</text>`;
  }
  for (const [from, to, label] of shades) {
    if (to <= first || from >= last) continue;
    const a = x(Math.max(from, first)), b = x(Math.min(to, last));
    const color = now ? 'mut' : 'bad';
    out += `<rect x="${a}" y="${top}" width="${b - a}" height="${y - top}" fill="var(--${color})" opacity=".18"/><text class="pl" x="${Math.min(a + 5, R - 180)}" y="${top + 15}" style="fill:var(--${color})">${label}</text>`;
  }
  if (now >= first && now < last)
    out += `<line x1="${x(now)}" x2="${x(now)}" y1="16" y2="${y}" stroke="var(--ink)" stroke-width="2"/><text class="pl" x="${x(now)}" y="12" text-anchor="middle">${t('chart_now')}</text>`;
  svg.setAttribute('height', y + 24);
  svg.innerHTML = out + `<line class="cur" y1="${top}" y2="${y}" stroke="var(--ink)" stroke-dasharray="3 3" visibility="hidden"/>`;
  // The labels go over the lines that cross them.
  svg.append(...svg.querySelectorAll('.pl'));
  svg.insertAdjacentHTML('beforeend', '<g class="dots"></g>');
  const dots = svg.querySelector('.dots');
  // The values at the cursor, next to their points.
  const drawDots = s => {
    const values = [];
    if (s.buy != null) values.push([priceY(s.buy), eur(s.buy, 3)]);
    if (separatePrice(s)) values.push([priceY(s.sell), eur(s.sell, 3)]);
    if (values.length === 2) {
      // Labels of prices that are close stay apart.
      const apart = values[1][0] - values[0][0], push = Math.max(0, 21 - Math.abs(apart)) / 2, down = apart < 0 ? -1 : 1;
      values[0][2] = values[0][0] - push * down;
      values[1][2] = values[1][0] + push * down;
    }
    if (!s.faded && s.soc != null) values.push([socY(s.soc), percent(s.soc)]);
    const at = x(s.t + QUARTER / 2), left = at > R - 78;
    dots.innerHTML = values.map(([dot, text, label = dot]) => {
      const wide = text.length * 7.5 + 10, from = left ? at - 9 - wide : at + 9;
      return `<circle cx="${at}" cy="${dot}" r="4.5" fill="var(--ink)" stroke="var(--bg)" stroke-width="2"/><rect x="${from}" y="${label - 10}" width="${wide}" height="20" rx="5" fill="var(--bg)" stroke="var(--line)"/><text class="v" x="${from + wide / 2}" y="${label + 4.5}" text-anchor="middle">${text}</text>`;
    }).join('');
  };

  const cursor = svg.querySelector('.cur');
  const start = now ? slots.findIndex(s => s.t + QUARTER > now) : slots.length - 1;
  readable(svg, read, slots.length, Math.max(0, start), {
    pick(e) {
      const time = first + (e.clientX - svg.getBoundingClientRect().left - L) / (R - L) * (last - first);
      const i = slots.findIndex(s => s.t + QUARTER > time);
      if (i < 0) return slots.length - 1;
      if (i > 0 && time < slots[i].t && time - slots[i - 1].t - QUARTER < slots[i].t - time) return i - 1;
      return i;
    },
    show(i, pointing) {
      const s = slots[i], does = action(s);
      cursor.setAttribute('x1', x(s.t + QUARTER / 2));
      cursor.setAttribute('x2', x(s.t + QUARTER / 2));
      cursor.setAttribute('visibility', pointing ? 'visible' : 'hidden');
      if (pointing) drawDots(s);
      else dots.innerHTML = '';
      const source = now ? t(s.faded ? 'read_manual' : s.planned ? 'read_plan' : 'read_measured') + ' · ' : '';
      const doing = s.faded ? '' : does === 'idle' ? t(s.bypass ? 'key_bypass' : 'key_idle') : t(READ_KEY[does], { power: kw(s.battery) });
      const notes = [s.buy == null ? t('read_no_price') : s.estimated ? t('read_estimated') : '', doing].filter(Boolean);
      // The chart has these at the cursor; a screen reader gets them here.
      const spoken = [s.buy != null && t('rate', { price: eur(s.buy, 3) }), separatePrice(s) && t('read_sell', { price: eur(s.sell, 3) }),
        !s.faded && s.soc != null && t(s.planned ? 'read_battery_end' : 'read_battery', { soc: num(s.soc, 0) })].filter(Boolean);
      return `<b>${source}${dayClock(s.t)}–${clock(s.t + QUARTER)}</b><p>${notes.join(' · ')}</p><p class="sr">${spoken.join(', ')}</p>${readPower(s, compare)}`;
    },
  });
}

// Every value keeps its place, so that it can be followed while moving.
function readPower(s, compare) {
  const cell = (name, value, more = '') => `<div${value ? '' : ' class="none"'}><dt>${name}</dt><dd>${value || '–'}${more}</dd></div>`;
  const column = (title, cells) => `<div class="side"><b>${t(title)}</b><dl>${cells.join('')}</dl></div>`;
  if (unit === 'eur') {
    // At a negative price the money goes the other way than usual.
    const amount = (power, rate, usual, other) => {
      if (s.faded || rate == null) return cell('–', '');
      const sum = power * rate / 4;
      return cell(`${num(power / 4, 2)}\u00a0kWh`, `${eur(Math.abs(sum), 3)} ${lower(t(sum < 0 ? other : usual))}`);
    };
    const [bought, sold] = trade(s);
    return column('flow_from_grid', [amount(bought, s.buy, 'side_paid', 'side_received')]) +
      column('flow_to_grid', [amount(sold, s.sell, 'side_received', 'side_paid')]);
  }
  const { from, to } = flowsOf(s);
  const expected = { solar: s.pv_forecast, house: s.house_forecast };
  const cells = side => side.map(([name, , power]) => cell(endName(name), !s.faded && power >= 0.05 && kw(power),
    compare && expected[name] != null ? `<small>${t('read_expected', { power: kw(expected[name]) })}</small>` : ''));
  return column('side_from', cells(from)) + column('side_to', cells(to));
}

// The heading and legend of the powers, with the choice between kW and euros.
function drawPowerHead(head, slots, compare) {
  const euros = unit === 'eur';
  head.querySelector('h3').textContent = t(euros ? 'money_title' : 'power_title');
  for (const button of head.querySelectorAll('[data-unit]')) button.setAttribute('aria-pressed', button.dataset.unit === unit);
  const total = key => slots.reduce((sum, s) => sum + (money(s)?.[key] ?? 0), 0);
  const planned = slots.some(s => s.planned);
  // Over recorded quarters alone, the sums say what the period cost.
  const sum = key => planned ? '' : ` <b>${eur(total(key))}</b>`;
  head.querySelector('.key').innerHTML = (euros
    ? `<span><i style="background:var(--in)"></i>${t('side_paid')}${sum('paid')}</span><span><i style="background:var(--ok)"></i>${t('side_received')}${sum('received')}</span>`
    : [['solar', 'solar'], ['own', 'battery'], ['in', 'grid'], ['house', 'house'], ['idle', 'loss']].map(([color, name]) => swatch(color, 'end_' + name)).join('')) +
    (planned ? `<span><i class="planned"></i>${t('key_planned')}</span>` : '') +
    (compare && !euros ? `<span>${t('key_forecast')}</span>` : '');
}

// The powers of this moment: sources left, destinations right, a band per
// flow. Meters don't tell which source feeds what. As in action(), solar power
// goes to the house first, then into the battery, then to the grid.
function drawFlow(svg, live) {
  const width = svg.clientWidth;
  if (!width) return;
  const { from, to } = flowsOf(live);
  const visible = ([name, , power]) => power >= (name === 'loss' ? 0.1 : 0.05);
  const sources = from.filter(visible), ends = to.filter(visible);
  const left = Object.fromEntries(from.map(([name, , power]) => [name, power]));
  const bands = [];
  for (const end of ['house', 'battery', 'grid', 'loss']) {
    let need = to.find(([name]) => name === end)[2];
    for (const source of Object.keys(left)) {
      if (source === end) continue;
      const power = Math.min(left[source], need);
      left[source] -= power;
      need -= power;
      if (power >= 0.02) bands.push({ source, end, power });
    }
  }
  const L = width < 420 ? 74 : 100, R = width - L, SLOT = 42, GAP = 6;
  const total = Math.max(0.001, sources.reduce((sum, s) => sum + s[2], 0));
  const scale = Math.min(84, 34 + 24 * Math.log2(1 + total)) / total;
  const size = list => list.reduce((sum, [, , power]) => sum + Math.max(SLOT, power * scale) + GAP, -GAP);
  // Room for three a side, so that the page stays put when one comes or goes.
  const height = Math.max(3 * SLOT + 2 * GAP, size(sources), size(ends));
  const place = list => {
    let y = (height - size(list)) / 2;
    return Object.fromEntries(list.map(([name, color, power]) => {
      const h = Math.max(3, power * scale), slot = Math.max(SLOT, h);
      const node = { color, power, h, y: y + (slot - h) / 2, middle: y + slot / 2, used: 0 };
      y += slot + GAP;
      return [name, node];
    }));
  };
  const a = place(sources), b = place(ends), middle = width / 2;
  let out = '';
  // From top to bottom on both sides, so that bands cross as little as possible.
  const order = ends.map(([name]) => name);
  for (const { source, end, power } of bands.sort((p, q) => order.indexOf(p.end) - order.indexOf(q.end))) {
    const s = a[source], e = b[end];
    if (!s || !e) continue;
    const h = Math.max(1.5, power * scale), y1 = s.y + s.used, y2 = e.y + e.used;
    s.used += power * scale;
    e.used += power * scale;
    out += `<path d="M${L + 10} ${y1}C${middle} ${y1} ${middle} ${y2} ${R - 10} ${y2}V${y2 + h}C${middle} ${y2 + h} ${middle} ${y1 + h} ${L + 10} ${y1 + h}Z" fill="var(--${s.color})" opacity=".4"/>`;
  }
  for (const [nodes, at, textAt, anchor] of [[a, L, L - 8, 'end'], [b, R - 10, R + 8, 'start']])
    for (const [name, n] of Object.entries(nodes))
      out += `<rect x="${at}" y="${n.y}" width="10" height="${n.h}" rx="2" fill="var(--${n.color})"/><text x="${textAt}" y="${n.middle - 4}" text-anchor="${anchor}">${endName(name)}</text><text class="v" x="${textAt}" y="${n.middle + 14}" text-anchor="${anchor}">${kw(n.power)}</text>`;
  svg.setAttribute('height', height);
  svg.innerHTML = out;
  const list = side => side.map(([name, , power]) => `${endName(name)} ${kw(power)}`).join(', ');
  svg.setAttribute('aria-label', `${t('side_from')}: ${list(sources)}. ${t('side_to')}: ${list(ends)}.`);
}

// A bar per day or month: {label, name, value, open}.
function drawBars(svg, read, bars) {
  const width = svg.clientWidth;
  if (!width) return;
  const L = 46, R = width - 4, height = width < 600 ? 222 : 284, top = 24, bottom = height - 46;
  const values = bars.map(b => b.value);
  const high = Math.max(0.5, ...values), low = Math.min(0, ...values);
  const y = v => bottom - (v - low) / (high - low) * (bottom - top);
  const step = (R - L) / bars.length, gap = Math.min(step * 0.25, 16);
  const scale = ticks(low, high, 4);
  let out = scale.values.map(v =>
    `<line x1="${L}" x2="${R}" y1="${y(v)}" y2="${y(v)}" stroke="var(--${Math.abs(v) < 1e-9 ? 'mut' : 'line'})"/><text x="${L - 8}" y="${y(v) + 4}" text-anchor="end">${tickText(v, scale.digits)}</text>`).join('');
  const every = Math.ceil((18 + 7 * Math.max(...bars.map(b => b.label.length))) / step);
  bars.forEach((b, i) => {
    const from = y(Math.max(b.value, 0)), to = y(Math.min(b.value, 0)), at = L + i * step;
    out += `<rect class="b" x="${at + gap / 2}" y="${from}" width="${step - gap}" height="${Math.max(to - from, 1)}" rx="${Math.min(4, step / 4)}" fill="var(--${b.value >= 0 ? METRICS[metric] : metric === 'cost' ? 'ok' : 'loss'})"/>`;
    const middle = at + step / 2;
    const value = tickText(b.value, MONEY.includes(metric) ? 2 : 1);
    if (step > value.length * 7.6) out += `<text class="pl" x="${middle}" y="${b.value < 0 ? to + 16 : from - 8}" text-anchor="middle">${value}</text>`;
    if ((bars.length - 1 - i) % every === 0) out += `<text x="${Math.min(middle, R - b.label.length * 3.8)}" y="${height - 6}" text-anchor="middle">${b.label}</text>`;
  });
  svg.setAttribute('height', height);
  svg.innerHTML = out;
  const rects = [...svg.querySelectorAll('.b')];
  readable(svg, read, bars.length, bars.length - 1, {
    pick: e => Math.max(0, Math.min(bars.length - 1, Math.floor((e.clientX - svg.getBoundingClientRect().left - L) / step))),
    show(i) {
      rects.forEach((r, k) => r.setAttribute('stroke', k === i ? 'var(--ink)' : 'none'));
      const b = bars[i];
      return `<b>${b.name}</b> <span>${MONEY.includes(metric) ? eur(b.value) : kwh(b.value)}</span>`;
    },
    label: t(range === 'all' ? 'open_month' : 'open_day'),
    open: i => bars[i].open(),
  });
}

// ---- Now

// Only join consecutive quarters in the same direction. Even a short
// pause matters when answering "until when?".
function actions(plan) {
  const runs = [];
  for (const s of plan) {
    if (s.faded || s.t + QUARTER <= state.now) continue;
    const does = action(s);
    let run = runs.at(-1);
    if (!run || run.does !== does || run.end !== s.t) {
      run = { does, start: s.t, energy: 0, bought: 0, money: 0, estimated: false };
      runs.push(run);
    }
    const energy = Math.abs(s.battery) / 4;
    run.end = s.t + QUARTER;
    run.energy += energy;
    if (does !== 'idle') run.money += worth(s) * energy;
    if (DIRECTION[does] > 0) run.bought += bought(s) / 4;
    run.estimated ||= s.estimated;
  }
  return runs;
}

// The list joins an action that only pauses for half an hour or less, and
// says so.
function periods(plan) {
  const list = [];
  const runs = actions(plan);
  runs.forEach((r, i) => {
    const last = list.at(-1), next = runs[i + 1];
    if (r.does === 'idle' && r.end - r.start <= HOUR / 2 && last?.end === r.start && next?.start === r.end && last.does === next.does) {
      last.pauses.push(r);
      last.end = r.end;
    } else if (last?.pauses.at(-1)?.end === r.start) {
      last.end = r.end;
      last.energy += r.energy;
      last.bought += r.bought;
      last.money += r.money;
      last.estimated ||= r.estimated;
    } else list.push({ ...r, pauses: [] });
  });
  return list;
}

const cut = () => state.live?.grid_connected === false;
const off = () => state.control === 'idle' && !state.switched_on;
const active = () => state.control === 'active' && !!state.live && !cut();
const auto = () => active() && !state.override;
const timeRange = (start, end) => dayClock(start) + '–' +
  (dateOf(start) === dateOf(end - 1) ? clock(end).replace('00:00', '24:00') : endClock(end));

function drawSchedule(plan) {
  const runs = periods(plan);
  $('next-title').textContent = t(state.control === 'dry_run' ? 'next_title_dry_run'
    : !active() ? 'next_inactive' : state.override ? 'next_midnight' : 'next_title');
  const more = $('expand-plan');
  const expanded = more.getAttribute('aria-expanded') === 'true';
  more.hidden = runs.length <= 5;
  more.textContent = t(expanded ? 'next_less' : 'next_more');
  $('next').innerHTML = runs.slice(0, expanded ? runs.length : 5).map(r => {
    // Up to a tenth from the other source is rounding in the plan.
    const share = r.bought / r.energy;
    const key = DIRECTION[r.does] <= 0 || share > 0.9 ? 'next_amount' : share > 0.1 ? 'next_amount_mix' : 'next_amount_store';
    const price = r.does === 'idle' ? '' : t(key, {
      energy: kwh(r.energy), price: eur(r.money / r.energy),
    });
    const [pause] = r.pauses;
    const detail = [
      r.estimated && price ? t('read_forecast_price', { price }) : price,
      r.pauses.length > 1 ? t('next_pauses', { count: r.pauses.length })
        : pause && t('next_pause', { time: `${clock(pause.start)}\u2060–\u2060${clock(pause.end)}` }),
    ].filter(Boolean).join(' · ');
    return `<li><i style="background:var(--${r.does})"></i><b>${upper(t(ACTION_KEY[r.does]))}</b>
      <span>${timeRange(r.start, r.end)}</span>${detail ? `<small>${detail}</small>` : ''}</li>`;
  }).join('') || `<li class="none">${t('next_none')}</li>`;
}

function drawNow() {
  if (!state || offline) return;
  drawStatus();
  const date = today();
  const plan = (timeline?.plan ?? []).filter(s => s.t + QUARTER > state.now)
    .map(s => ({ ...s, planned: true, faded: !!state.override && dateOf(s.t) === date }));
  $('facts').hidden = !timeline;
  $('plan').hidden = !plan.length;
  $('plan-message').hidden = !!plan.length;
  if (!plan.length) $('plan-message').textContent = t(timeline ? 'plan_empty' : 'failed');
  if (!timeline) return;
  const { cheapest_start: start, cheapest_hours: hours, month_cost, month_saved } = timeline;
  $('cheap').hidden = !start || !plan.length;
  if (start) {
    $('cheap-label').textContent = t('fact_cheapest', { hours: hours.toLocaleString(LOCALE) });
    $('cheap-time').textContent = timeRange(start, start + hours * HOUR);
  }
  $('month-label').textContent = t('fact_month', { month: when(state.now, { month: 'long' }) });
  $('month-value').textContent = eur(month_cost);
  $('month-saved').textContent = t('fact_saved', { amount: eur(month_saved) });
  if (!plan.length) return;
  drawSchedule(plan);
  const chart = $('now-chart');
  const small = chart.clientWidth < 600, before = plan[0].t - (small ? 3 : 6) * HOUR;
  const until = addDays(date, 1);
  const slots = timeline.past.filter(s => s.t >= before).concat(plan.filter(s => !small || s === plan[0] || dateOf(s.t) <= until));
  const signature = [slots[0].t, slots.at(-1).t, state.override].join();
  if (chart.view !== signature) chart.reading = null;
  chart.view = signature;
  const estimate = slots.find(s => s.estimated);
  $('now-key').innerHTML = actionKey() + priceKey(slots) +
    (slots.some(s => s.faded) ? `<span><i class="striped"></i>${t('read_manual')}</span>` : '') +
    (estimate ? `<span>${t('chart_expected_price', { time: dayClock(estimate.t) })}</span>` : '');
  drawQuarters(chart, $('now-read'), slots, {
    now: state.now,
    shades: state.outage ? [[state.outage.start, state.outage.end, t('outage_planned')]] : [],
  });
}

function drawStatus() {
  const { live, soc, control, override, outage } = state;
  const does = live ? action(live) : 'idle';
  const bar = $('bat');
  bar.className = !live || cut() ? 'bad' : does;
  bar.style.setProperty('--soc', Math.max(0, Math.min(100, soc ?? 0)) + '%');
  const title = !live ? t('hero_no_victron') : cut() ? t('hero_power_cut')
    : t({ 1: 'hero_charging', '-1': 'hero_discharging', 0: 'hero_idle' }[DIRECTION[does]], { power: `<span>${kw(live.battery)}</span>` });
  $('hero').innerHTML = title;
  $('hero-use').hidden = !live || cut() || does === 'idle';
  if (does !== 'idle') $('hero-use').textContent = t(USE_KEY[does]);
  $('hero-sub').textContent = !live ? t('hero_no_victron_sub') : cut()
    ? (does === 'idle' ? t('hero_power_cut_sub') : t('cut_power', { action: t(DIRECTION[does] > 0 ? 'key_charge' : 'key_discharge'), power: kw(live.battery) }))
    : untilText(does);
  // When the GX goes offline, soc can be the starting value of an old plan.
  $('charge').hidden = !live || soc == null;
  $('pct').textContent = soc == null ? '' : percent(soc);
  $('usable').textContent = state.usable == null ? '' : t('hero_usable', { energy: num(state.usable, 0) + ' kWh' });
  const flows = [];
  if (state.buy != null && !cut()) {
    flows.push([t('flow_price'), eur(state.buy)]);
    if (separatePrice(state)) flows.push([t('flow_sell_price'), eur(state.sell)]);
  }
  $('now-flow').toggleAttribute('hidden', !live);
  if (live) drawFlow($('now-flow'), live);
  $('flow').hidden = !flows.length;
  $('flow').innerHTML = flows.map(([name, value]) => `<div><dt>${name}</dt><dd>${value}</dd></div>`).join('');

  const dry = control === 'dry_run', manual = active() && override;
  const mark = dry || off() ? 'off' : !active() ? 'paused' : manual ? 'manual' : 'auto';
  $('control').hidden = false;
  $('mark').innerHTML = ICONS[mark];
  $('mark').setAttribute('class', 'icon ' + mark);
  const status = dry ? t('control_dry_run') : off() ? t('control_off')
    : !active() ? t('control_paused')
    : manual ? t('control_manual', { mode: lower(t('mode_' + override)) }) : t('control_auto');
  if ($('mst').textContent !== status) $('mst').textContent = status;
  const reasons = [];
  if (manual) reasons.push(t('control_until_midnight'));
  if (mark === 'paused' && state.why) reasons.push(upper(state.why));
  if (!live) reasons.push(t('sys_no_data_help'));
  if (dry) reasons.push(t('control_plan_only'));
  $('control-note').hidden = !reasons.length && mark !== 'paused';
  $('control-note').firstElementChild.textContent = reasons.join(' · ');
  $('control-note').lastElementChild.hidden = !!manual;
  $('control-on').hidden = !off();
  $('manual-stop').hidden = !override || dry || off();
  $('manual').hidden = !active();
  $('manual').lastElementChild.textContent = t(manual ? 'manual_change' : 'manual_open');
  $('outage').lastElementChild.textContent = t(outage ? 'outage_change' : 'outage_open');

  drawProblem($('problem'));
  $('setpoint').hidden = state.stale_setpoint == null;
  if (state.stale_setpoint != null) $('setpoint').textContent = setpointWarning();
  $('outage-note').hidden = !outage;
  if (outage) {
    const { start, end, soc } = outage;
    $('outage-when').textContent = t('outage_when', {
      start: shortDate(dateOf(start)) + ' ' + clock(start),
      end: dateOf(start) === dateOf(end) ? clock(end) : shortDate(dateOf(end)) + ' ' + clock(end),
    });
    $('outage-soc').hidden = soc == null || !auto() || start < state.now;
    if (soc != null) $('outage-soc').textContent = t('outage_soc', { soc: num(soc, 0) });
  }
}

const setpointWarning = () => t('setpoint_warning', { power: num(state.stale_setpoint, 0) + ' W' });

function drawProblem(element) {
  const message = [failed && t('failed'), state.problem].filter(Boolean).join(' ');
  element.hidden = !message;
  if (element.textContent !== message) element.textContent = message;
}

function untilText(does) {
  const fallback = does === 'idle' && state.live.bypass ? t('hero_bypass') : '';
  if (!auto() || !timeline) return fallback;
  const [current, next] = actions(timeline.plan);
  if (!current || current.start > state.now) return fallback;
  if (DIRECTION[current.does] !== DIRECTION[does]) return t('plan_now', { action: t(ACTION_KEY[current.does]) });
  if (!next || next.start !== current.end || next.does === does) return fallback;
  const time = dateOf(next.start) === today() ? clock(next.start) : dayClock(next.start);
  return t('hero_next', { time, action: t(ACTION_KEY[next.does]) });
}

// ---- History

const today = () => dateOf(state.now);
const monthText = date => dateText(date, { month: 'long', year: 'numeric' });
const dayText = date => dateText(date, { weekday: 'short', day: 'numeric', month: 'short' });
const monthStart = date => date.slice(0, 7) + '-01';
const moveMonth = (date, direction) => monthStart(addDays(monthStart(date), direction > 0 ? 31 : -1));
let historyRequest = 0, historyError = false;

function show(nextRange, nextEnd, drill = false) {
  if (drill) parents.push({ range, end, label: $('per').textContent, reading: $('history-chart').reading });
  range = nextRange;
  end = nextEnd;
  $('history-chart').reading = null;
  loadHistory();
  if (drill) {
    scrollTo(0, 0);
    $('back-period').focus({ preventScroll: true });
  }
}

async function loadHistory() {
  if (!state || offline) return;
  const request = ++historyRequest;
  const key = [range, end].join();
  const byDay = range === 'day';
  historyError = false;
  if ($('history').period !== key) {
    $('history').period = key;
    $('history-chart').reading = null;
    $('history-plot').hidden = $('tot').hidden = $('bill').hidden = $('how').hidden = true;
    $('history-message').hidden = false;
    $('history-message').textContent = t('hero_loading');
  }
  drawPeriod();
  try {
    const [records, detail] = await Promise.all([
      get('api/days'),
      byDay ? get('api/history' + (end ? `?day=${end}` : '')) : null,
    ]);
    if (request !== historyRequest || offline) return;
    days = records;
    quarters = detail;
  } catch (error) {
    if (request !== historyRequest) return;
    console.error(error);
    historyError = true;
  }
  drawHistory();
}

function drawPeriod() {
  const last = end ?? today(), first = days?.[0]?.date;
  let label, from;
  if (range === 'day') {
    from = last;
    label = end ? dayText(end) : t('period_last_day');
  } else if (range === 'all') {
    label = first ? t('period_since', { date: dateText(first, { day: 'numeric', month: 'short', year: 'numeric' }) }) : t('range_all');
  } else if (range === 'calendar') {
    from = monthStart(last);
    label = monthText(last);
    if (first > from && monthStart(first) === from) label += ` (${t('month_from', { date: shortDate(first) })})`;
  } else {
    from = addDays(last, 1 - RANGE_DAYS[range]);
    label = `${shortDate(from)} – ${shortDate(last)}`;
  }
  for (const button of $('range').children) {
    button.setAttribute('aria-pressed', button.dataset.range === range && !(range === 'day' && end));
  }
  const parent = parents.at(-1);
  $('back-period').hidden = !parent;
  if (parent) $('back-period').textContent = t('back_to', { period: parent.label });
  if ($('per').textContent !== label) $('per').textContent = label;
  const rolling = range === 'day' && !end;
  $('earlier').hidden = $('later').hidden = range === 'all';
  $('earlier').disabled = !first || from <= first;
  $('later').disabled = !end || (range === 'calendar' ? monthStart(last) >= monthStart(today()) : last >= today());
  $('earlier').classList.toggle('wide', rolling);
  $('earlier').textContent = rolling ? '‹ ' + t('yesterday') : '‹';
  $('earlier').setAttribute('aria-label', t(rolling ? 'yesterday' : 'earlier'));
}

function drawHistory() {
  if (!state || offline) return;
  drawPeriod();
  const chart = $('history-chart'), read = $('history-read'), byDay = range === 'day';
  const last = end ?? today();
  let shown = [], totals;
  if (byDay) {
    totals = quarters?.totals;
  } else if (days) {
    if (range === 'calendar') shown = days.filter(d => monthStart(d.date) === monthStart(last));
    else if (range === 'all') shown = days;
    else {
      const from = addDays(last, 1 - RANGE_DAYS[range]);
      shown = days.filter(d => d.date >= from && d.date <= last);
    }
    totals = Object.fromEntries([...Object.keys(METRICS), ...BILL].map(m => [m, shown.reduce((sum, d) => sum + d[m], 0)]));
  }
  const empty = historyError || !(byDay ? quarters?.slots.length : shown.length);
  $('history-message').hidden = !empty;
  $('history-plot').hidden = $('tot').hidden = $('bill').hidden = $('how').hidden = empty;
  if (empty) {
    $('history-message').textContent = t(historyError ? 'failed' : 'history_empty');
    return;
  }
  $('tot').className = byDay ? 'day' : '';
  const focus = document.activeElement.dataset.metric;
  $('tot').innerHTML = Object.keys(METRICS).map(m => {
    const text = `<span>${t('total_' + m)}</span><b>${MONEY.includes(m) ? eur(totals[m]) : kwh(totals[m])}</b>`;
    return byDay ? `<div>${text}</div>` : `<button data-metric="${m}" aria-pressed="${m === metric}">${text}</button>`;
  }).join('');
  if (focus) $('tot').querySelector('[data-metric="' + focus + '"]')?.focus({ preventScroll: true });
  $('bill').innerHTML = BILL.map(m => `<span>${t('total_' + m)} <b>${eur(totals[m])}</b></span>`).join('');
  const title = byDay ? t('day_title') : t(range === 'all' ? 'per_month' : 'per_day',
    { what: t('total_' + metric), unit: MONEY.includes(metric) ? '€' : 'kWh' });
  $('history-title').textContent = title;
  chart.setAttribute('aria-label', title);
  $('compare-label').hidden = !byDay || unit === 'eur';
  $('history-power').hidden = !byDay;
  if (byDay) {
    const slots = quarters.slots, compare = $('compare').checked;
    return drawQuarters(chart, read, slots, { compare, shades: powerCuts(slots) });
  }
  if (range === 'all') {
    const months = {};
    for (const d of shown) (months[monthStart(d.date)] ??= []).push(d);
    return drawBars(chart, read, Object.entries(months).map(([month, list]) => ({
      // The first month, when the recording began partway. There's no room
      // for the dates on a phone; the box below has them too.
      label: list[0] === shown[0] && list[0].date > month && list.length > 1 && chart.clientWidth >= 600 ? `${+list[0].date.slice(8)}–${shortDate(list.at(-1).date)}`
        : dateText(month, { month: 'short', ...(month.endsWith('-01-01') ? { year: '2-digit' } : {}) }),
      name: monthText(month) + (list[0] === shown[0] && list[0].date > month ? ` (${t('month_from', { date: shortDate(list[0].date) })})` : ''),
      value: list.reduce((sum, d) => sum + d[metric], 0),
      open: () => show('calendar', month, true),
    })));
  }
  drawBars(chart, read, shown.map(d => ({
    label: range === 'week' ? dateText(d.date, { weekday: 'short' }) : shortDate(d.date),
    name: dayText(d.date),
    value: d[metric],
    open: () => show('day', d.date, true),
  })));
}

function powerCuts(slots) {
  const cuts = [];
  for (const s of slots.filter(s => s.power_cut)) {
    if (cuts.at(-1)?.[1] === s.t) cuts.at(-1)[1] = s.t + QUARTER;
    else cuts.push([s.t, s.t + QUARTER, t('outage_shade')]);
  }
  return cuts;
}

// ---- System

const OK = '<svg width="22" height="22" viewBox="0 0 24 24" fill="none" stroke-width="2.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 12.5l5 5L20 6.5"/></svg>';
const WARN = '<svg class="warn" width="22" height="22" viewBox="0 0 24 24" fill="none" stroke-width="2.6" stroke-linecap="round" aria-hidden="true"><path d="M12 4v10M12 19.5v.1"/></svg>';

let systemRequest = 0;
async function loadSystem() {
  const request = ++systemRequest;
  try {
    const data = await get('api/system');
    if (request !== systemRequest || offline) return;
    system = data;
  } catch (error) {
    if (request !== systemRequest) return;
    console.error(error);
    system = null;
    $('sys-title').textContent = t('failed');
    $('sys-rows').replaceChildren();
    $('sys-problem').hidden = true;
    return;
  }
  drawSystem();
}

function drawSystem() {
  const focus = document.activeElement;
  const focusedRow = focus.closest('details')?.dataset.row;
  const rows = [], alerts = [];
  const row = (name, good, value, lines, neutral = false) => {
    const old = $('sys-rows').querySelector(`[data-row="${name}"]`);
    const open = old?.open || (!good && !old?.classList.contains('issue'));
    const body = lines.filter(Boolean).map(line => line.startsWith('<') ? line : `<p>${line}</p>`).join('');
    const icon = neutral ? `<svg class="icon" aria-hidden="true" viewBox="0 0 24 24">${ICONS.off}</svg>` : good ? OK : WARN;
    const summary = `${icon}<b>${t('sys_' + name)}</b><span>${value}</span>`;
    (good ? rows : alerts).push(body
      ? `<details data-row="${name}" class="${good ? '' : 'issue'}" ${open ? 'open' : ''}><summary>${summary}</summary><div class="lines">${body}</div></details>`
      : `<div class="plain ${good ? '' : 'issue'}">${summary}</div>`);
  };
  const { battery, warnings, prices, weather, models, sensors, week } = system;
  const live = !!state.live && system.live, dry = state.control === 'dry_run';
  row('victron', live && !warnings.length && !cut(), t(!live ? 'sys_no_data' : cut() ? 'hero_power_cut' : 'sys_live'), [
    !live && t('sys_no_data_help'),
    cut() && t('hero_power_cut_sub'),
    ...warnings.map(esc),
    battery && t('sys_battery', { capacity: kwh(battery.capacity), reserve: num(battery.reserve, 0) }),
    battery && t('sys_power', { charge: kw(battery.charge), discharge: kw(battery.discharge) }),
  ]);
  const paused = !dry && !off() && !active();
  row('control', !paused && state.stale_setpoint == null,
    t(dry ? 'sys_dry_run' : off() ? 'sys_off' : paused ? 'sys_paused' : state.override ? 'sys_manual' : 'sys_on'),
    dry ? [t('sys_dry_run_help')] : [
      paused && esc(upper(state.why ?? '')),
      state.stale_setpoint != null && setpointWarning(),
      `<button class="btn" aria-haspopup="dialog" id="control-switch" data-on="${off()}">${t(off() ? 'control_turn_on' : 'control_turn_off')}</button>`,
    ], (off() || dry) && state.stale_setpoint == null);
  const known = prices.until > state.now;
  row('prices', known, known ? t('sys_prices_until', { time: endClock(prices.until) }) : t('sys_prices_none'),
    [prices.checked && t('sys_checked', { time: dayClock(prices.checked) })]);
  if (weather.updated) row('weather', true, dayClock(weather.updated), [
    weather.station?.temperature != null ? t('sys_station', { temperature: num(weather.station.temperature) + ' °C' }) : t('sys_no_station'),
  ]);
  row('models', true, t('sys_models_use', { count: models.filter(m => m.better != null).length, total: models.length }), [
    t('sys_models_help'),
    ...models.map(m => `<div class="m">${t('model_' + m.name)}<div><i style="width:${Math.max(0, m.better ?? 0)}%"></i></div><span>${m.better == null ? t('sys_learning') : num(m.better, 0) + ' %'}</span></div>`),
  ]);
  if (sensors.length) {
    const missing = sensors.filter(s => s.since == null).length;
    row('sensors', !missing, missing ? t('sys_sensors_missing', { count: missing }) : t('sys_sensors_count', { count: sensors.length }),
      sensors.slice().sort((a, b) => (a.since != null) - (b.since != null)).map(s => {
        const name = TEXT['sensor_' + s.role] ? t('sensor_' + s.role) : esc(s.role);
        const since = s.since == null ? t('sys_sensor_none') : t('sys_sensor_since', { date: when(s.since, { day: 'numeric', month: 'short', year: 'numeric' }) });
        return `<p class="sensor"><b>${name}</b> · ${since}<small>${esc(s.entity)}</small></p>`;
      }));
  }
  if (week && week.possible > 0) row('week', true, t('sys_week_share', { share: num(week.saved / week.possible * 100, 0) }),
    [t('sys_week_help', { saved: eur(week.saved), possible: eur(week.possible) })]);
  drawProblem($('sys-problem'));
  const title = t(!$('sys-problem').hidden || alerts.length ? 'system_attention' : dry ? 'control_dry_run' : off() ? 'control_off' : 'system_ok');
  if ($('sys-title').textContent !== title) $('sys-title').textContent = title;
  $('sys-rows').innerHTML = alerts.concat(rows).join('');
  if (focusedRow) {
    const target = focus.id === 'control-switch' ? $('control-switch') : $('sys-rows').querySelector(`[data-row="${focusedRow}"] summary`);
    target?.focus({ preventScroll: true });
  }
}

// ---- Views and refreshing

const VIEWS = ['now', 'history', 'system'];
const view = () => VIEWS.includes(location.hash.slice(1)) ? location.hash.slice(1) : 'now';
function showView() {
  const current = view();
  $('offline').hidden = !offline;
  for (const v of VIEWS) $(v).hidden = offline || v !== current;
  for (const a of document.querySelectorAll('nav a'))
    a.hash === '#' + current ? a.setAttribute('aria-current', 'page') : a.removeAttribute('aria-current');
  if (offline || !state) return;
  return ({ now: drawNow, history: loadHistory, system: loadSystem })[current]();
}

let drawnFor = null, refreshRequest = 0;
async function refresh(force = false) {
  const request = ++refreshRequest;
  try {
    const data = await get('api/state');
    if (request !== refreshRequest) return;
    state = data;
    zone = state.tz ?? zone;
    offline = false;
  } catch (error) {
    if (request !== refreshRequest) return;
    console.error(error);
    offline = true;
    drawnFor = null;
    for (const dialog of document.querySelectorAll('dialog[open]')) dialog.close('cancel');
    openChoices(false);
    return showView();
  }
  const made = [state.planned_at, Math.floor(state.now / QUARTER), state.override, state.outage?.start,
    state.outage?.end, state.control, state.switched_on, state.why, state.problem, state.live?.grid_connected,
    state.stale_setpoint].join();
  if (!force && made === drawnFor) {
    if (view() === 'now') drawStatus();
    if (view() === 'system' && !system) await loadSystem();
    if (view() === 'history' && historyError) await loadHistory();
    return;
  }
  drawnFor = null;
  try {
    const data = await get('api/timeline');
    if (request !== refreshRequest) return;
    timeline = data;
    drawnFor = made;
  } catch (error) {
    if (request !== refreshRequest) return;
    console.error(error);
    timeline = null;
  }
  await showView();
}

// One at a time, and only while someone can see it.
async function poll() {
  if (!document.hidden) await refresh();
  setTimeout(poll, 5000);
}
addEventListener('visibilitychange', () => { if (!document.hidden) refresh(); });
addEventListener('hashchange', () => { showView(); scrollTo(0, 0); });
let width = innerWidth;
addEventListener('resize', () => {
  if (innerWidth === width) return;
  width = innerWidth;
  if (view() === 'now') drawNow();
  if (view() === 'history' && !$('history-plot').hidden) drawHistory();
});

$('retry').onclick = () => refresh(true);
$('sys-foot').textContent = `${t('sys_debug_help')} ${t('sys_version', { version: document.documentElement.dataset.version })}`;
$('expand-plan').onclick = e => {
  const button = e.currentTarget;
  button.setAttribute('aria-expanded', button.getAttribute('aria-expanded') !== 'true');
  drawNow();
};
$('month').onclick = () => {
  parents = [];
  metric = 'cost';
  range = 'calendar';
  end = monthStart(today());
};
for (const head of document.querySelectorAll('.power-head')) head.onclick = e => {
  const chosen = e.target.closest('[data-unit]')?.dataset.unit;
  if (!chosen || chosen === unit) return;
  unit = chosen;
  view() === 'now' ? drawNow() : drawHistory();
};
$('compare').onchange = drawHistory;
// The rare interventions, behind "Options".
for (const [id, icon] of [['manual', 'manual'], ['outage', 'outage']])
  $(id).querySelector('svg').innerHTML = ICONS[icon];
const openChoices = open => {
  $('choices').hidden = !open;
  $('toggle').setAttribute('aria-expanded', open);
};
$('toggle').onclick = () => openChoices($('choices').hidden);
for (const event of ['click', 'focusin'])
  document.addEventListener(event, e => { if (!$('picker').contains(e.target)) openChoices(false); });
$('picker').onkeydown = e => {
  if (e.key !== 'Escape' || $('choices').hidden) return;
  openChoices(false);
  $('toggle').focus();
};
// Closing a dialog gives the focus back to the row, not to a hidden button.
const openDialog = id => {
  if (!$('choices').hidden) $('toggle').focus();
  openChoices(false);
  $(id).returnValue = '';
  $(id).showModal();
};
const confirmed = (title, yes, act) => {
  $('confirm-title').textContent = t(title);
  $('confirm-yes').textContent = t(yes);
  $('confirm').onclose = () => { if ($('confirm').returnValue === 'ok') act(); };
  openDialog('confirm');
};
$('control-on').onclick = () => confirmed('turn_on_title', 'turn_on', () => post('api/control', { enabled: 'on' }));
$('manual-stop').onclick = () => {
  $('toggle').focus();
  post('api/override', { mode: 'auto' });
};
$('manual').onclick = () => {
  $('modes').innerHTML = MODES.map(mode =>
    `<label class="opt"><input type="radio" name="mode" value="${mode}" ${state.override === mode ? 'checked' : ''}>${t('mode_' + mode)}<span>${t(`mode_${mode}_sub`)}</span></label>`).join('');
  $('manual-apply').disabled = true;
  openDialog('manual-dialog');
};
$('modes').onchange = e => { $('manual-apply').disabled = e.target.value === state.override; };
$('manual-dialog').onclose = () => {
  if ($('manual-dialog').returnValue === 'ok') post('api/override', { mode: $('modes').querySelector(':checked').value });
};
$('outage-hours').innerHTML = [1, 2, 4, 8, 12, 24, 48].map(h =>
  `<option value="${h}">${t('outage_hours', { hours: h })}</option>`).join('');
$('outage-edit').onclick = $('outage').onclick = () => {
  $('outage-intro').textContent = t(auto() ? 'outage_intro' : 'outage_inactive');
  const { start, end } = state.outage ?? {};
  $('outage-title').textContent = t(start ? 'outage_change' : 'outage_title');
  $('outage-start').value = start ? `${dateOf(start)}T${clock(start)}` : addDays(today(), 1) + 'T08:00';
  $('outage-hours').value = start ? (end - start) / HOUR : 4;
  openDialog('outage-dialog');
};
$('outage-dialog').onclose = () => {
  if ($('outage-dialog').returnValue === 'ok')
    post('api/outage', { expected: 'on', start: $('outage-start').value, hours: $('outage-hours').value });
};
$('outage-clear').onclick = () => confirmed('outage_clear_title', 'outage_clear', () => post('api/outage', { expected: 'off' }));
$('range').innerHTML = ['day', 'week', 'month', 'all'].map(r =>
  `<button data-range="${r}">${t('range_' + r)}</button>`).join('');
$('range').onclick = e => {
  const r = e.target.dataset.range;
  if (!r) return;
  parents = [];
  show(r, null);
};
$('back-period').onclick = async () => {
  const parent = parents.pop();
  range = parent.range;
  end = parent.end;
  const request = loadHistory();
  $('history-chart').reading = parent.reading;
  await request;
  if (!$('history-plot').hidden) $('history-chart').focus();
};
$('tot').onclick = e => {
  const button = e.target.closest('[data-metric]');
  if (button && range !== 'day') { metric = button.dataset.metric; drawHistory(); }
};
const step = direction => {
  if (range === 'calendar') return show(range, moveMonth(end, direction));
  const size = range === 'day' ? 1 : RANGE_DAYS[range];
  const date = addDays(end ?? today(), direction * size);
  show(range, range !== 'day' && date >= today() ? null : date);
};
$('earlier').onclick = () => step(-1);
$('later').onclick = () => step(1);
$('sys-rows').onclick = e => {
  const button = e.target.closest('#control-switch');
  if (!button) return;
  const on = button.dataset.on === 'true';
  confirmed(on ? 'turn_on_title' : 'control_turn_off_title', on ? 'turn_on' : 'control_turn_off',
    () => post('api/control', { enabled: on ? 'on' : 'off' }));
};

showView();
poll();
}
