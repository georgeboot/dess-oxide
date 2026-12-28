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
const signed = v => (v < -0.05 ? '−' : '') + kw(v);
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
const dateOf = time => new Intl.DateTimeFormat('sv-SE', { timeZone: zone }).format(time * 1000);
const noon = date => Date.parse(date + 'T12:00Z') / 1000;
const addDays = (date, days) => new Date((noon(date) + days * 86400) * 1000).toISOString().slice(0, 10);
const dateText = (date, options) => when(noon(date), options, 'UTC');
const shortDate = date => dateText(date, { day: 'numeric', month: 'short' });

for (const e of document.querySelectorAll('[data-t]')) e.textContent = t(e.dataset.t);
for (const e of document.querySelectorAll('[data-label]')) e.ariaLabel = t(e.dataset.label);
$('now-chart').ariaLabel = t('plan_title');
$('history-chart').ariaLabel = t('tab_history');

// ---- State

let state = null, timeline = null, days = null, system = null;
let offline = false;
let range = 'day', end = null, metric = 'saved';
let quarters = null; // the day or 24 hours shown in the history

const ICONS = {
  auto: '<circle cx="12" cy="12" r="11" fill="currentColor" stroke="none"/><path stroke="var(--bg)" stroke-width="2.6" d="m6.8 12.2 3.4 3.4 7-7.3"/>',
  manual: '<path d="M7.5 13V5a1.6 1.6 0 0 1 3.2 0v5-7a1.6 1.6 0 0 1 3.2 0v7-5a1.6 1.6 0 0 1 3.2 0v6-3a1.6 1.6 0 0 1 3.2 0v6a7.7 7.7 0 0 1-13.9 4.6L2.5 13a1.8 1.8 0 0 1 2.8-2.2L7.5 13Z"/>',
  paused: '<path d="M10.3 4a2 2 0 0 1 3.4 0l8 14a2 2 0 0 1-1.7 3H4a2 2 0 0 1-1.7-3ZM12 9v5m0 3v.2"/>',
  off: '<path d="M12 2v10M6.5 5a9 9 0 1 0 11 0"/>',
  outage: '<path d="M8 3v5m8-5v5M5 8h14v2a7 7 0 0 1-14 0ZM12 17v5"/>',
};
const MODES = ['hold', 'charge', 'discharge', 'self_consumption'];
const METRICS = { saved: 'in', house: 'house', pv: 'sun', import: 'mut', export: 'mut' };
const RANGE_DAYS = { week: 7, month: 30 };

const get = async path => {
  const response = await fetch(path, { cache: 'no-store' });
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
  await refresh();
};
let failed = false;

// ---- Charts

// What the battery does; under 100 W it's the inverters' own draw.
const action = power => power > 0.1 ? 'in' : power < -0.1 ? 'out' : 'idle';
const ACTION_KEY = { in: 'key_charge', out: 'key_discharge', idle: 'key_idle' };

const swatch = (color, key) => `<span><i style="background:var(--${color})"></i>${t(key)}</span>`;
const actionKey = () => swatch('in', 'key_charge') + swatch('out', 'key_discharge') + swatch('idle', 'key_idle');
const powerKey = () => swatch('house', 'key_house') + swatch('sun', 'key_solar') + swatch('mut', 'key_grid');
const sellsForLess = slots => slots.some(s => s.buy != null && Math.abs(s.buy - s.sell) > 0.0005);
const sellKey = slots => sellsForLess(slots) ? swatch('ink', 'key_sell') : '';

// About `count` round values within [low, high].
const ticks = (low, high, count) => {
  const raw = (high - low) / count, scale = 10 ** Math.floor(Math.log10(raw));
  const step = [1, 2, 5, 10].map(k => k * scale).find(s => s >= raw * 0.75);
  const out = [];
  for (let k = Math.ceil(low / step - 1e-9); k * step <= high + 1e-9; k++) out.push(k * step);
  return { values: out, digits: Math.max(0, -Math.floor(Math.log10(step) + 1e-9)) };
};
const tickText = (v, digits) => (v < -1e-9 ? '−' : '') + num(Math.abs(v), digits);

const hint = () => `<span>${t(matchMedia('(hover: none)').matches ? 'hint_tap' : 'hint_hover')}</span>`;

// Reading a chart: `pick` gives the item under a pointer event, `show` marks
// it. Arrow keys step through; Enter opens.
function readable(svg, count, first, { pick, show, clear, open }) {
  const set = i => { svg.reading = i; show(i); };
  const reset = () => { svg.reading = null; clear(); };
  reset();
  svg.style.cursor = open ? 'pointer' : '';
  svg.onpointermove = svg.onpointerdown = e => set(pick(e));
  svg.onpointerleave = svg.onblur = reset;
  svg.onclick = open ? e => open(pick(e)) : null;
  svg.onkeydown = e => {
    const step = { ArrowRight: 1, ArrowLeft: -1 }[e.key];
    if (step) {
      e.preventDefault();
      set(Math.max(0, Math.min(count - 1, (svg.reading ?? first) + step)));
    } else if (e.key === 'Enter' && open && svg.reading != null) open(svg.reading);
  };
}

// Quarter hours: the price as bars in the colour of what the battery does,
// its charge below, and the powers when asked. `shades` are [from, to, label].
function drawQuarters(svg, read, slots, { now = 0, power, compare, shades = [], idle }) {
  const width = svg.clientWidth;
  if (!width) return;
  const small = width < 600, L = 46, R = width - 4;
  const first = slots[0].t, last = slots.at(-1).t + QUARTER;
  const x = time => L + (time - first) / (last - first) * (R - L);
  const barWidth = x(first + QUARTER) - L;
  const priceHeight = small ? 150 : 200, socHeight = 90, powerHeight = small ? 130 : 160, gap = 34, top = 22;
  let y = top, out = '';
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

  const prices = slots.flatMap(s => [s.buy, s.sell]).filter(v => v != null);
  const high = Math.max(0.1, ...prices) * 1.04, low = Math.min(0, ...prices) * 1.04;
  const priceY = v => y + priceHeight - (v - low) / (high - low) * priceHeight;
  // "now" near the left edge would run into the unit.
  const unitRight = now > first && x(now) - L < 100;
  out += `<text class="pl" x="${unitRight ? R : L}" y="12" text-anchor="${unitRight ? 'end' : 'start'}">${t('chart_price')}</text>`;
  const scale = ticks(low, high, 4);
  for (const v of scale.values) out += grid(priceY(v), tickText(v, scale.digits));
  const between = barWidth > 4 ? 1.2 : barWidth > 2.4 ? 0.5 : 0;
  for (const s of slots) {
    if (s.buy == null) continue;
    const from = priceY(Math.max(s.buy, 0)), to = priceY(Math.min(s.buy, 0));
    out += `<rect x="${x(s.t)}" y="${from}" width="${Math.max(barWidth - between, 0.8)}" height="${Math.max(to - from, 1)}" fill="var(--${action(s.battery)})" opacity="${s.faded ? 0.2 : s.estimated ? 0.45 : 1}"/>`;
  }
  if (sellsForLess(slots)) out += path(s => s.sell, priceY, 'stroke="var(--ink)" stroke-width="1.5"', true);
  const estimated = slots.find(s => s.estimated);
  if (estimated && !small) out += `<text x="${x(estimated.t) + 4}" y="12">${t('chart_expected_price')}</text>`;
  y += priceHeight + gap;

  const socY = v => y + socHeight - v / 100 * socHeight;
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
    if (s.faded || gapBefore(i)) area();
    if (!s.faded) run.push(s);
  });
  area();
  y += socHeight;

  if (power) {
    y += gap;
    const values = slots.flatMap(s => [s.house, s.pv, s.grid, ...(compare ? [s.house_forecast, s.pv_forecast] : [])]).filter(v => v != null);
    const top = Math.max(1, ...values), bottom = Math.min(0, ...values);
    const powerY = v => y + powerHeight - (v - bottom) / (top - bottom) * powerHeight;
    const scale = ticks(bottom, top, 4);
    out += `<text class="pl" x="${L}" y="${y - 10}">kW</text>`;
    for (const v of scale.values) out += grid(powerY(v), tickText(v, scale.digits));
    const line = (key, color, dashed) => path(s => s.faded ? null : s[key], powerY,
      `stroke="var(--${color})" stroke-width="2" ${dashed ? 'stroke-dasharray="4 4" opacity=".75"' : ''}`);
    out += line('grid', 'mut') + line('pv', 'sun') + line('house', 'house');
    if (compare) out += line('pv_forecast', 'sun', true) + line('house_forecast', 'house', true);
    y += powerHeight;
  }

  const perLabel = (last - first) / HOUR / (width / 50);
  const every = perLabel > 6 ? 12 : perLabel > 3 ? 6 : 3;
  for (const s of slots) {
    const hour = hourOf(s.t), at = x(s.t);
    if (!clock(s.t).endsWith(':00') || hour % every || at > R - 16 || at < L + 6) continue;
    out += `<line x1="${at}" x2="${at}" y1="${y}" y2="${y + 5}" stroke="var(--mut)"/><text x="${at}" y="${y + 19}" text-anchor="middle" ${hour ? '' : 'class="pl"'}>${hour ? clock(s.t) : weekday(s.t)}</text>`;
  }
  for (const [from, to, label] of shades) {
    if (to <= first || from >= last) continue;
    const a = x(Math.max(from, first)), b = x(Math.min(to, last));
    out += `<rect x="${a}" y="${top}" width="${b - a}" height="${y - top}" fill="var(--bad)" opacity=".14"/><text x="${a + 5}" y="${top + 15}" style="fill:var(--bad);font-weight:600">${label}</text>`;
  }
  if (now > first && now < last)
    out += `<line x1="${x(now)}" x2="${x(now)}" y1="16" y2="${y}" stroke="var(--ink)" stroke-width="2"/><text class="pl" x="${x(now)}" y="12" text-anchor="middle">${t('chart_now')}</text>`;
  svg.setAttribute('height', y + 24);
  svg.innerHTML = out + `<line class="cur" y1="${top}" y2="${y}" stroke="var(--ink)" stroke-dasharray="3 3" visibility="hidden"/>`;
  // The labels go over the lines that cross them.
  svg.append(...svg.querySelectorAll('.pl'));

  const cursor = svg.querySelector('.cur');
  readable(svg, slots.length, Math.max(0, slots.findIndex(s => s.t + QUARTER > now)), {
    pick(e) {
      const time = first + (e.clientX - svg.getBoundingClientRect().left - L) / (R - L) * (last - first);
      const i = slots.findIndex(s => s.t + QUARTER > time);
      return i < 0 ? slots.length - 1 : i;
    },
    show(i) {
      const s = slots[i], does = action(s.battery);
      cursor.setAttribute('x1', x(s.t + QUARTER / 2));
      cursor.setAttribute('x2', x(s.t + QUARTER / 2));
      cursor.setAttribute('visibility', 'visible');
      const price = s.buy == null ? t('read_no_price') : eur(s.buy, 3);
      const parts = [s.estimated ? t('read_forecast_price', { price }) : price];
      if (s.buy != null && Math.abs(s.buy - s.sell) > 0.0005) parts.push(t('read_sell', { price: eur(s.sell, 3) }));
      if (!s.faded) {
        parts.push(does === 'idle' ? t(s.bypass ? 'key_bypass' : 'key_idle') : `${t(ACTION_KEY[does])} ${kw(s.battery)}`);
        if (s.soc != null) parts.push(t('read_battery', { soc: num(s.soc, 0) }));
        if (power) parts.push(`${t('key_house')} ${kw(s.house)}`, `${t('key_solar')} ${kw(Math.max(0, s.pv))}`, `${t('key_grid')} ${signed(s.grid)}`);
      }
      read.innerHTML = `${dayClock(s.t)} ` + parts.map(p => `<span>${p}</span>`).join('');
    },
    clear() {
      cursor.setAttribute('visibility', 'hidden');
      read.innerHTML = idle;
    },
  });
}

// A bar per day or month: {label, name, value, open}.
function drawBars(svg, read, bars) {
  const width = svg.clientWidth;
  if (!width) return;
  const L = 46, R = width - 4, height = width < 600 ? 230 : 300, top = 12, bottom = height - 26;
  const values = bars.map(b => b.value);
  const high = Math.max(0.5, ...values), low = Math.min(0, ...values);
  const y = v => bottom - (v - low) / (high - low) * (bottom - top);
  const step = (R - L) / bars.length, gap = Math.max(2, Math.min(step * 0.25, 16));
  const scale = ticks(low, high, 4);
  let out = scale.values.map(v =>
    `<line x1="${L}" x2="${R}" y1="${y(v)}" y2="${y(v)}" stroke="var(--${Math.abs(v) < 1e-9 ? 'mut' : 'line'})"/><text x="${L - 8}" y="${y(v) + 4}" text-anchor="end">${tickText(v, scale.digits)}</text>`).join('');
  const every = Math.ceil((18 + 7 * Math.max(...bars.map(b => b.label.length))) / step);
  bars.forEach((b, i) => {
    const from = y(Math.max(b.value, 0)), to = y(Math.min(b.value, 0)), at = L + i * step;
    out += `<rect class="b" x="${at + gap / 2}" y="${from}" width="${step - gap}" height="${Math.max(to - from, 1)}" rx="${Math.min(4, step / 4)}" fill="var(--${b.value < 0 ? 'idle' : METRICS[metric]})"/>`;
    if ((bars.length - 1 - i) % every === 0) out += `<text x="${at + step / 2}" y="${height - 6}" text-anchor="middle">${b.label}</text>`;
  });
  svg.setAttribute('height', height);
  svg.innerHTML = out;
  const rects = [...svg.querySelectorAll('.b')];
  readable(svg, bars.length, bars.length, {
    pick: e => Math.max(0, Math.min(bars.length - 1, Math.floor((e.clientX - svg.getBoundingClientRect().left - L) / step))),
    show(i) {
      rects.forEach((r, k) => r.setAttribute('opacity', k === i ? 1 : 0.45));
      const b = bars[i];
      read.innerHTML = `${b.name} <span>${metric === 'saved' ? eur(b.value) : kwh(b.value)}</span><span>${t('bar_click')}</span>`;
    },
    clear() {
      rects.forEach(r => r.setAttribute('opacity', 1));
      read.innerHTML = hint();
    },
    open: i => bars[i].open(),
  });
}

function clearChart(svg, read, text) {
  svg.innerHTML = '';
  svg.setAttribute('height', 0);
  svg.reading = svg.onpointermove = svg.onpointerdown = svg.onpointerleave = svg.onblur = svg.onclick = svg.onkeydown = null;
  read.innerHTML = `<span>${text}</span>`;
}

// ---- Now

// What the plan does from here, with short pauses inside one action joined.
function actions(plan) {
  const runs = [];
  for (const s of plan) {
    const does = action(s.battery);
    if (does === 'idle') continue;
    const energy = Math.abs(s.battery) / 4, last = runs.at(-1);
    const price = does === 'in' ? s.buy : s.sell;
    if (last && last.does === does && s.t - last.end <= 1.5 * HOUR) {
      last.end = s.t + QUARTER;
      last.energy += energy;
      last.money += price * energy;
    } else runs.push({ does, start: s.t, end: s.t + QUARTER, energy, money: price * energy });
  }
  return runs.filter(r => r.energy >= 3);
}

// The plan as shown: an override holds until midnight, so what was planned
// until then won't happen.
const shownPlan = () => {
  const today = dateOf(state.now);
  return timeline.plan.map(s => state.override && dateOf(s.t) === today ? { ...s, faded: true } : s);
};

function drawNow() {
  drawStatus();
  if (!state || !timeline) return;
  const plan = shownPlan(), chart = $('now-chart'), read = $('now-read');
  const runs = actions(plan.filter(s => !s.faded));
  $('next-title').textContent = t(state.control === 'dry_run' ? 'next_title_dry_run' : 'next_title');
  $('next').innerHTML = runs.slice(0, 5).map(r =>
    `<li><i style="background:var(--${r.does})"></i><span>${dayClock(r.start)}–${clock(r.end).replace('00:00', '24:00')}</span><b>${t(r.does === 'in' ? 'next_charge' : 'next_discharge')}</b><em>${t('next_amount', { energy: num(r.energy, 0) + ' kWh', price: eur(r.money / r.energy) })}</em></li>`).join('')
    || `<li class="none">${t('next_none')}</li>`;
  const facts = [];
  if (timeline.cheapest_start) facts.push([t('fact_cheapest', { hours: num(timeline.cheapest_hours, timeline.cheapest_hours % 1 ? 1 : 0) }), dayClock(timeline.cheapest_start)]);
  facts.push([t('fact_month'), eur(timeline.month_saved)]);
  $('facts').innerHTML = facts.map(([name, value]) => `<p class="fact">${name}<b>${value}</b></p>`).join('');
  $('now-key').innerHTML = actionKey() + sellKey(plan);
  if (chart.reading != null) return; // someone is looking at a value
  if (!plan.length) return clearChart(chart, read, t('plan_empty'));
  // On a phone: a shorter run-up, and up to tomorrow night.
  const small = innerWidth < 600, before = plan[0].t - (small ? 3 : 6) * HOUR;
  const until = addDays(dateOf(state.now), 1);
  const slots = timeline.past.filter(s => s.t >= before).concat(plan.filter(s => !small || dateOf(s.t) <= until));
  drawQuarters(chart, read, slots, {
    now: state.now,
    power: $('power').checked,
    shades: state.outage ? [[state.outage.start, state.outage.end, t('outage_shade')]] : [],
    idle: hint() + ($('power').checked ? `<span class="key">${powerKey()}</span>` : ''),
  });
}

function drawStatus() {
  const bar = $('bat');
  if (offline || !state) {
    if (!offline) return;
    bar.className = 'bad';
    $('hero').textContent = t('hero_no_server');
    $('hero-sub').textContent = t('hero_no_server_sub');
    $('flow').innerHTML = '';
    // Who's in control isn't known now.
    $('control').hidden = true;
    return;
  }
  const { live, soc, control } = state;
  const does = live ? action(live.battery) : 'idle';
  const cut = live && !live.grid_connected;
  bar.className = !live || cut ? 'bad' : does;
  bar.style.setProperty('--soc', (soc ?? 0) + '%');
  $('hero').textContent = !live ? t('hero_no_victron') : cut ? t('hero_power_cut')
    : t({ in: 'hero_charging', out: 'hero_discharging', idle: 'hero_idle' }[does], { power: kw(live.battery) });
  $('hero-sub').textContent = !live ? t('hero_no_victron_sub') : cut ? t('hero_power_cut_sub') : untilText(does);
  $('pct').innerHTML = soc == null ? '' : `${num(soc, 0)}${LANG === 'nl' ? ' ' : ''}%${state.usable == null ? '' : `<small>${t('hero_usable', { energy: num(state.usable, 0) + ' kWh' })}</small>`}`;
  const flows = [];
  if (live) {
    flows.push([t('flow_house'), kw(live.house)], [t('flow_solar'), kw(Math.max(0, live.pv))]);
    if (!cut) flows.push([t(live.grid < 0 ? 'flow_to_grid' : 'flow_from_grid'), kw(live.grid)]);
  }
  if (state.buy != null) {
    flows.push([t('flow_price'), eur(state.buy)]);
    if (Math.abs(state.buy - state.sell) > 0.0005) flows.push([t('flow_sell_price'), eur(state.sell)]);
  }
  $('flow').innerHTML = flows.map(([name, value]) => `<div><dt>${name}</dt><dd>${value}</dd></div>`).join('');

  const off = control === 'idle' && !state.switched_on;
  const manual = control === 'active' && state.override;
  const mark = control === 'dry_run' || off ? 'off' : control === 'idle' ? 'paused' : manual ? 'manual' : 'auto';
  $('control').hidden = false;
  $('mark').innerHTML = ICONS[mark];
  $('mark').setAttribute('class', 'icon ' + mark);
  // Only when it changes: a screen reader reads out every new text.
  const status = control === 'dry_run' ? t('control_dry_run') : off ? t('control_off')
    : control === 'idle' ? t('control_paused')
    : manual ? t('control_manual', { mode: lower(t('mode_' + state.override)) })
    : t('control_auto');
  if ($('mst').textContent !== status) $('mst').textContent = status;
  const note = manual ? t('control_until_midnight') : mark === 'paused' && state.why ? upper(state.why) : '';
  $('control-note').hidden = !note;
  $('control-note').textContent = note;
  $('control-on').hidden = !off;
  $('manual-stop').hidden = !state.override || control === 'dry_run' || off;
  $('manual').hidden = control !== 'active';
  $('manual').lastElementChild.textContent = t(manual ? 'manual_change' : 'manual_open');
  $('outage').lastElementChild.textContent = t(state.outage ? 'outage_change' : 'outage_open');

  const problem = failed ? t('failed') : state.problem;
  $('problem').hidden = !problem;
  $('problem').textContent = problem ?? '';
  $('setpoint').hidden = state.stale_setpoint == null;
  if (state.stale_setpoint != null) $('setpoint').textContent = t('setpoint_warning', { power: num(state.stale_setpoint, 0) + ' W' });
  $('outage-note').hidden = !state.outage;
  if (state.outage) {
    const { start, end, soc } = state.outage;
    $('outage-when').textContent = t('outage_when', { start: dayClock(start), end: dateOf(start) === dateOf(end) ? clock(end) : dayClock(end) });
    $('outage-soc').hidden = soc == null;
    if (soc != null) $('outage-soc').textContent = t('outage_soc', { soc: num(soc, 0) });
  }
}

// Until when it goes on like this, if the plan says so and is followed.
function untilText(does) {
  const bypass = does === 'idle' && state.live.bypass;
  const unknown = bypass ? t('hero_bypass') : '';
  if (state.control !== 'active' || state.override) return unknown;
  const next = actions(timeline?.plan ?? [])[0];
  if (!next) return unknown;
  const going = next.start <= state.now;
  if (does === 'idle' ? going : !going || next.does !== does) return unknown;
  const time = going ? next.end : next.start;
  return t(bypass ? 'hero_bypass_until' : 'hero_until', { time: dateOf(time) === dateOf(state.now) ? clock(time) : dayClock(time) });
}

// ---- History

const today = () => dateOf(state.now);
const show = (nextRange, nextEnd) => {
  range = nextRange;
  end = nextEnd && nextEnd < today() ? nextEnd : null;
  loadHistory();
};

async function loadHistory() {
  if (!state) return;
  try {
    if (range === 'day') {
      const asked = end, loaded = await get('api/history' + (asked ? `?day=${asked}` : ''));
      if (range !== 'day' || end !== asked) return; // moved on meanwhile
      quarters = loaded;
    }
    days = await get('api/days');
  } catch (error) {
    console.error(error);
    return clearChart($('history-chart'), $('history-read'), t('failed'));
  }
  drawHistory();
}

function drawHistory() {
  $('range').innerHTML = ['day', 'week', 'month', 'all'].map(r =>
    `<button data-range="${r}" aria-pressed="${r === range}">${t('range_' + r)}</button>`).join('');
  if (!days) return;
  const chart = $('history-chart'), read = $('history-read'), byDay = range === 'day';
  const first = days[0]?.date ?? today(), last = end ?? today();
  let shown = [], totals, label, from;
  if (byDay) {
    if (!quarters) return;
    totals = quarters.totals;
    label = end ? dateText(end, { weekday: 'short', day: 'numeric', month: 'short' }) : t('period_last_day');
  } else {
    from = range === 'all' ? first : addDays(last, 1 - RANGE_DAYS[range]);
    shown = days.filter(d => d.date >= from && d.date <= last);
    totals = Object.fromEntries(Object.keys(METRICS).map(m => [m, shown.reduce((sum, d) => sum + d[m], 0)]));
    label = range === 'all' ? t('period_since', { date: shortDate(first) }) : `${shortDate(from)} – ${shortDate(last)}`;
  }
  $('per').textContent = label;
  $('later').disabled = !end || range === 'all';
  $('earlier').disabled = range === 'all' || (byDay ? !!end && end <= first : from <= first);
  $('tot').className = byDay ? 'day' : '';
  $('tot').innerHTML = Object.keys(METRICS).map(m =>
    `<button data-metric="${m}" ${byDay ? 'tabindex="-1"' : `aria-pressed="${m === metric}"`}>${t('total_' + m)}<b>${m === 'saved' ? eur(totals[m]) : kwh(totals[m])}</b></button>`).join('');
  $('history-title').textContent = byDay ? t('day_title') : t(range === 'all' ? 'per_month' : 'per_day', { what: t('total_' + metric) });
  $('compare-label').hidden = $('history-key').hidden = !byDay;
  if (chart.reading != null && chart.view === `${range} ${end} ${metric}`) return;
  chart.view = `${range} ${end} ${metric}`;

  if (byDay) {
    const slots = quarters.slots, compare = $('compare').checked;
    $('history-key').innerHTML = actionKey() + sellKey(slots) + powerKey() + (compare ? `<span>${t('key_forecast')}</span>` : '');
    if (!slots.length) return clearChart(chart, read, t('history_empty'));
    return drawQuarters(chart, read, slots, { power: true, compare, shades: powerCuts(slots), idle: hint() });
  }
  if (!shown.length) return clearChart(chart, read, t('history_empty'));
  if (range === 'all') {
    const months = {};
    for (const d of shown) (months[d.date.slice(0, 7)] ??= []).push(d);
    return drawBars(chart, read, Object.entries(months).map(([month, list]) => ({
      label: dateText(month + '-15', { month: Object.keys(months).length > 5 ? 'short' : 'long' }),
      name: dateText(month + '-15', { month: 'long', year: 'numeric' }),
      value: list.reduce((sum, d) => sum + d[metric], 0),
      open: () => show('month', list.at(-1).date),
    })));
  }
  drawBars(chart, read, shown.map(d => ({
    label: range === 'week' ? dateText(d.date, { weekday: 'short' }) : shortDate(d.date),
    name: dateText(d.date, { weekday: 'short', day: 'numeric', month: 'short' }),
    value: d[metric],
    // Today so far is in the last 24 hours.
    open: () => show('day', d.date),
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

async function loadSystem() {
  try {
    system = await get('api/system');
  } catch (error) {
    return console.error(error);
  }
  drawSystem();
}

function drawSystem() {
  if (!system || !state) return;
  const open = new Set([...document.querySelectorAll('#sys-rows details[open]')].map(d => d.dataset.row));
  let attention = !!state.problem;
  const row = (name, good, value, lines) => {
    attention ||= !good;
    const body = lines.filter(Boolean).map(line => line.startsWith('<') ? line : `<p>${line}</p>`).join('');
    return `<details data-row="${name}" ${open.has(name) ? 'open' : ''}><summary>${good ? OK : WARN}${t('sys_' + name)}<span>${value}</span></summary><div class="lines">${body}</div></details>`;
  };
  const { battery, warnings, prices, weather, models, sensors, week } = system;
  const rows = [row('victron', system.live && !warnings.length, t(system.live ? 'sys_live' : 'sys_no_data'), [
    !system.live && t('sys_no_data_help'),
    ...warnings.map(esc),
    battery && t('sys_battery', { capacity: kwh(battery.capacity), reserve: num(battery.reserve, 0) }),
    battery && t('sys_power', { charge: kw(battery.charge), discharge: kw(battery.discharge) }),
  ])];
  const off = state.control === 'idle' && !state.switched_on;
  rows.push(row('control', state.control !== 'idle' || off,
    t(state.control === 'dry_run' ? 'sys_dry_run' : off ? 'sys_off' : state.control === 'idle' ? 'sys_paused' : 'sys_on'),
    state.control === 'dry_run' ? [t('sys_dry_run_help')] : [
      !off && state.control === 'idle' && esc(state.why ?? ''),
      `<button class="btn" id="control-switch" data-on="${off}">${t(off ? 'control_turn_on' : 'control_turn_off')}</button>`,
    ]));
  rows.push(row('prices', !!prices.until, prices.until ? t('sys_prices_until', { time: endClock(prices.until) }) : t('sys_prices_none'),
    [prices.checked && t('sys_checked', { time: clock(prices.checked) })]));
  if (weather.updated) rows.push(row('weather', true, t('sys_updated', { time: clock(weather.updated) }), [
    weather.station?.temperature != null ? t('sys_station', { temperature: num(weather.station.temperature) + ' °C' }) : t('sys_no_station'),
  ]));
  rows.push(row('models', true, t('sys_models_use', { count: models.filter(m => m.better != null).length, total: models.length }), [
    t('sys_models_help'),
    ...models.map(m => `<div class="m">${t('model_' + m.name)}<div><i style="width:${Math.max(0, m.better ?? 0)}%"></i></div><span>${m.better == null ? t('sys_learning') : num(m.better, 0) + ' %'}</span></div>`),
  ]));
  if (sensors.length) {
    const missing = sensors.filter(s => s.since == null).length;
    rows.push(row('sensors', !missing, missing ? t('sys_sensors_missing', { count: missing }) : t('sys_sensors_count', { count: sensors.length }),
      sensors.map(s => `${esc(s.entity)}: ${s.since == null ? t('sys_sensor_none') : t('sys_sensor_since', { date: when(s.since, { day: 'numeric', month: 'short', year: 'numeric' }) })}`)));
  }
  if (week && week.possible > 0) rows.push(row('week', true, t('sys_week_share', { share: num(Math.max(0, week.saved / week.possible * 100), 0) }),
    [t('sys_week_help', { saved: eur(week.saved), possible: eur(week.possible) })]));
  $('sys-title').textContent = t(attention ? 'system_attention' : 'system_ok');
  $('sys-rows').innerHTML = (state.problem ? `<p class="note bad">${esc(state.problem)}</p>` : '') + rows.join('');
  $('sys-foot').textContent = `${t('sys_debug_help')} ${t('sys_version', { version: document.documentElement.dataset.version })}`;
}

// ---- Views and refreshing

const VIEWS = ['now', 'history', 'system'];
const view = () => VIEWS.includes(location.hash.slice(1)) ? location.hash.slice(1) : 'now';
function showView() {
  const current = view();
  for (const v of VIEWS) $(v).hidden = v !== current;
  for (const a of document.querySelectorAll('nav a'))
    a.hash === '#' + current ? a.setAttribute('aria-current', 'page') : a.removeAttribute('aria-current');
  ({ now: drawNow, history: loadHistory, system: loadSystem })[current]();
}

let drawnFor = null;
async function refresh() {
  try {
    state = await get('api/state');
    zone = state.tz ?? zone;
    offline = false;
  } catch (error) {
    console.error(error);
    offline = true;
    return drawStatus();
  }
  // The rest changes with the plan and every quarter hour.
  const made = [state.planned_at, Math.floor(state.now / QUARTER), state.override, state.outage?.start, state.outage?.end].join();
  if (made === drawnFor) return drawStatus();
  try {
    timeline = await get('api/timeline');
    drawnFor = made;
  } catch (error) {
    console.error(error);
  }
  showView();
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
  ({ now: drawNow, history: drawHistory, system: () => {} })[view()]();
});

$('power').onchange = drawNow;
$('compare').onchange = drawHistory;
// The rare interventions, behind "Options".
for (const [id, icon] of [['manual', 'manual'], ['outage', 'outage'], ['outage-note', 'outage']])
  $(id).querySelector('svg').innerHTML = ICONS[icon];
const openChoices = open => {
  $('choices').hidden = !open;
  $('toggle').ariaExpanded = String(open);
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
  openChoices(false);
  $('toggle').focus();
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
$('outage').onclick = () => {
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
$('range').onclick = e => { const r = e.target.dataset.range; if (r) show(r, null); };
$('tot').onclick = e => {
  const button = e.target.closest('[data-metric]');
  if (button && range !== 'day') { metric = button.dataset.metric; drawHistory(); }
};
const step = direction => {
  const size = range === 'day' ? 1 : RANGE_DAYS[range];
  show(range, addDays(end ?? today(), direction * size));
};
$('earlier').onclick = () => step(-1);
$('later').onclick = () => step(1);
$('sys-rows').onclick = async e => {
  const button = e.target.closest('#control-switch');
  if (!button) return;
  const on = button.dataset.on === 'true';
  if (!on && !button.dataset.sure) {
    button.dataset.sure = 'yes';
    button.textContent = t('control_turn_off_confirm');
    return;
  }
  await post('api/control', { enabled: on ? 'on' : 'off' });
  drawSystem();
};

showView();
poll();
}
