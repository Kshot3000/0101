'use strict';
{
const $ = id => document.getElementById(id);
const fmt = (n, d = 0) => n.toLocaleString('en-US', { minimumFractionDigits: d, maximumFractionDigits: d });

/* Seeded random numbers, so drawings look the same on every visit. */
const seeded = s => () => {
  s = s + 0x6d2b79f5 | 0;
  let t = Math.imul(s ^ s >>> 15, 1 | s);
  t = t + Math.imul(t ^ t >>> 7, 61 | t) ^ t;
  return ((t ^ t >>> 14) >>> 0) / 4294967296;
};

/* The digits 0101 on a 29 by 11 grid of windows. */
const COLS = 29, ROWS = 11;
const GLYPH = { 0: ['01110', '10001', '10001', '10001', '10001', '10001', '01110'], 1: ['00100', '01100', '00100', '00100', '00100', '00100', '01110'] };
const isDigit = (c, r) => {
  const x = c - 3, y = r - 2;
  if (x < 0 || y < 0 || y > 6 || x > 22 || x % 6 === 5) return false;
  return GLYPH['0101'[Math.floor(x / 6)]][y][x % 6] === '1';
};

/* Blocks found at random, each linking to the newest blocks its miner had seen. */
class Dag {
  constructor(rnd, delay) { this.rnd = rnd; this.delay = delay; this.blocks = []; this.n = 0; }
  add(t) {
    const seen = this.blocks.filter(b => b.t <= t - this.delay);
    const used = new Set(seen.flatMap(b => b.parents));
    const parents = seen.filter(b => !used.has(b)).slice(-4);
    const best = seen.reduce((a, b) => !a || b.h > a.h ? b : a, null);
    const busy = this.blocks.filter(b => t - b.t < 1.15).map(b => b.lane);
    const free = [0, 1, 2, 3, 4].filter(l => !busy.includes(l));
    const lanes = free.length ? free : [0, 1, 2, 3, 4];
    const b = { t, parents, best, h: best ? best.h + 1 : 0, lane: lanes[Math.floor(this.rnd() * lanes.length)], id: this.n++ };
    this.blocks.push(b);
    return b;
  }
}
const gap = rnd => -Math.log(1 - rnd());

/* ---------- Hero scene ---------- */
{
  const cv = $('scene'), g = cv.getContext('2d'), hero = cv.parentElement;
  const still = matchMedia('(prefers-reduced-motion: reduce)').matches;
  const lit = Array.from({ length: ROWS }, (_, r) => Array.from({ length: COLS }, (_, c) => isDigit(c, r)));
  const rnd = seeded(101), dag = new Dag(rnd, 0.9);
  let W = 0, H = 0, S = null, back = null, now = 0, next = 0, last = 0, playing = !still, visible = true, raf = 0;
  const fly = 1.1; // seconds a window takes to rise into the sky

  for (let t = -40; t < 0; t += gap(rnd) * 0.95 + 0.05) dag.add(t);

  const box = (c, x, y, w, h, f) => { c.fillStyle = f; c.fillRect(x, y, w, h); };
  const rr = (c, x, y, w, h, r) => { c.beginPath(); c.roundRect(x, y, w, h, r); };

  function windowAt(c, col, row) {
    const { x, y, u } = S, wx = x + (col + 1) * u, wy = y + (row + 0.9) * u, w = u * 0.7, h = u * 0.78, on = lit[row][col];
    const rs = seeded(col * 97 + row * 1013 + 5), kind = Math.floor(rs() * 6);
    box(c, wx - 1, wy - 1, w + 2, h + 2, '#280a17');
    if (!on) {
      box(c, wx, wy, w, h, '#5b2135');
      c.fillStyle = '#7a3143'; c.beginPath(); c.moveTo(wx + w * 0.55, wy); c.lineTo(wx + w * 0.95, wy); c.lineTo(wx + w * 0.4, wy + h); c.lineTo(wx, wy + h); c.fill();
    } else {
      const f = c.createLinearGradient(0, wy, 0, wy + h); f.addColorStop(0, '#fff3c4'); f.addColorStop(1, '#ffc95e');
      box(c, wx, wy, w, h, f);
      const d = '#7a2a2c';
      if (kind < 3) { // a computer on a desk
        box(c, wx, wy + h * 0.82, w, h * 0.18, d);
        box(c, wx + w * 0.22, wy + h * 0.42, w * 0.5, h * 0.3, d);
        box(c, wx + w * 0.26, wy + h * 0.46, w * 0.42, h * 0.21, '#fffdf2');
        box(c, wx + w * 0.44, wy + h * 0.7, w * 0.07, h * 0.14, d);
      } else if (kind === 3) { // a plant
        box(c, wx + w * 0.58, wy + h * 0.78, w * 0.24, h * 0.22, d);
        c.fillStyle = '#a8433a';
        for (const a of [-0.7, 0, 0.7]) { c.beginPath(); c.ellipse(wx + w * 0.7 + a * w * 0.16, wy + h * 0.6, w * 0.07, h * 0.2, a, 0, 7); c.fill(); }
      } else if (kind === 4) { // curtains
        c.fillStyle = '#ef8a55';
        for (const s of [0, 1]) { c.beginPath(); c.moveTo(wx + s * w, wy); c.lineTo(wx + w * (s ? 0.55 : 0.45), wy); c.quadraticCurveTo(wx + w * (s ? 0.8 : 0.2), wy + h * 0.5, wx + w * (s ? 0.8 : 0.2), wy + h); c.lineTo(wx + s * w, wy + h); c.fill(); }
      } else { // someone at home
        c.fillStyle = d; c.beginPath(); c.arc(wx + w * 0.4, wy + h * 0.5, w * 0.13, 0, 7); c.fill();
        rr(c, wx + w * 0.2, wy + h * 0.66, w * 0.4, h * 0.4, w * 0.14); c.save(); c.clip(); box(c, wx, wy, w, h, d); c.restore();
      }
      box(c, wx + w * 0.48, wy, Math.max(1, w * 0.04), h, '#5b213566');
    }
    box(c, wx - u * 0.06, wy + h, w + u * 0.12, Math.max(1.5, u * 0.08), '#8a3a45');
  }

  function tower(c, x, y, w, base, wall, shade, winOn, winOff, s, seed) {
    box(c, x, y, w, base - y, wall); box(c, x, y, w * 0.16, base - y, shade); box(c, x - 3, y - 5, w + 6, 6, shade);
    const r = seeded(seed), n = Math.max(2, Math.floor((w * 0.8) / s)), step = (w * 0.8) / n;
    for (let yy = y + s * 0.7; yy < base - s; yy += s * 1.15) for (let i = 0; i < n; i++)
      box(c, x + w * 0.19 + i * step, yy, step * 0.55, s * 0.6, r() < 0.24 ? winOn : winOff);
  }

  function tree(c, x, y, s) {
    box(c, x - s * 0.05, y - s * 0.6, s * 0.1, s * 0.6, '#250914');
    for (const [dx, dy, r, f] of [[0, -0.95, 0.42, '#3d1022'], [-0.3, -0.7, 0.33, '#3d1022'], [0.3, -0.68, 0.34, '#3d1022'], [0.14, -1.05, 0.24, '#6a2032'], [0.38, -0.78, 0.18, '#6a2032']]) {
      c.fillStyle = f; c.beginPath(); c.arc(x + dx * s, y + dy * s, r * s, 0, 7); c.fill();
    }
  }

  function layout() {
    const dpr = Math.min(devicePixelRatio || 1, 2);
    W = hero.clientWidth; H = hero.clientHeight;
    cv.width = W * dpr; cv.height = H * dpr;
    const hb = hero.getBoundingClientRect(), last = $('intro').lastElementChild.getBoundingClientRect();
    const textEnd = last.bottom - hb.top, wide = W > 960, ground = H - (wide ? 62 : 66);
    const u = Math.min(W * 0.9 / (COLS + 1.7), (ground - textEnd - (wide ? 36 : 130)) / (ROWS + 1.4));
    const bw = (COLS + 1.7) * u, bh = (ROWS + 1.4) * u;
    S = { u, x: wide ? Math.min(W - bw - W * 0.07, W * 0.5 - bw * 0.4) : (W - bw) / 2, y: ground - bh, bw, bh, ground, wide,
      sky: wide ? { x0: Math.max(W * 0.5, last.left - hb.left + 700), y0: 100, y1: ground - bh - 60 } : { x0: -30, y0: textEnd + 26, y1: ground - bh - 30 } };
    back = document.createElement('canvas'); back.width = cv.width; back.height = cv.height;
    const c = back.getContext('2d'); c.scale(dpr, dpr); g.setTransform(dpr, 0, 0, dpr, 0, 0);
    paint(c); draw();
  }

  function paint(c) {
    const { u, x, y, bw, bh, ground, wide } = S;
    const sky = c.createLinearGradient(0, 0, 0, ground);
    sky.addColorStop(0, '#f0592f'); sky.addColorStop(0.5, '#fb8c5a'); sky.addColorStop(1, '#ffd2a1');
    box(c, 0, 0, W, H, sky);
    // sun
    const sx = wide ? W * 0.9 : W * 0.8, sy = y + bh * 0.12, sr = Math.max(70, Math.min(W * 0.13, 190));
    for (const [k, a] of [[1.7, 0.13], [1.32, 0.2], [1, 1]]) { c.globalAlpha = a; c.fillStyle = '#ffe9b0'; c.beginPath(); c.arc(sx, sy, sr * k, 0, 7); c.fill(); }
    c.globalAlpha = 1;
    // long flat evening clouds
    const cr = seeded(8);
    for (let i = 0; i < 9; i++) {
      const w = W * (0.12 + cr() * 0.2), cx = wide ? W * (0.6 + cr() * 0.4) : cr() * W * 1.1 - w / 2, cy = wide ? 90 + cr() * (y - 60) : S.sky.y0 + cr() * bh * 0.6;
      c.fillStyle = '#ffd9bd3d'; rr(c, cx, cy, w, 14, 7); c.fill(); rr(c, cx + w * 0.2, cy - 10, w * 0.45, 14, 7); c.fill(); rr(c, cx + w * 0.35, cy + 9, w * 0.55, 10, 5); c.fill();
    }
    // far city, then nearer city
    const fr = seeded(21);
    for (let px = -20; px < W + 40;) { const w = 34 + fr() * 60, h = bh * (0.45 + fr() * 0.7); box(c, px, ground - h, w, h, '#f79a6a'); if (fr() < 0.3) box(c, px + w / 2, ground - h - 22, 3, 22, '#f79a6a'); px += w + fr() * 8; }
    for (let px = -30, i = 0; px < W + 40; i++) { const w = 60 + fr() * 70, h = bh * (0.35 + fr() * 0.5); tower(c, px, ground - h, w, ground, '#cf5136', '#b8432f', '#ffd98a', '#b0402f', 17, i + 40); px += w + 6; }
    // next-door buildings
    const nb = (nx, w, k, s) => tower(c, nx, ground - bh * k, w, ground, '#7d2634', '#671c2c', '#ffd275', '#5a1828', Math.max(12, u * 0.95), s);
    if (x > 60) { nb(x - 190, 170, 0.72, 3); nb(x - 400, 190, 0.5, 4); nb(x - 640, 220, 0.62, 9); nb(x - 860, 200, 0.45, 12); }
    if (W - x - bw > 40) { nb(x + bw + 22, 180, 0.6, 5); nb(x + bw + 224, 220, 0.8, 6); nb(x + bw + 470, 220, 0.5, 7); }
    // the slab: roof furniture, wall, shaded edge
    const roof = '#3d1022';
    box(c, x + bw * 0.12, y - u * 1.5, u * 2.6, u * 1.5, roof); box(c, x + bw * 0.12 + u * 0.3, y - u * 1.1, u * 0.7, u * 1.1, '#280a17');
    box(c, x + bw * 0.74, y - u * 0.7, u * 0.14, u * 0.7, roof); box(c, x + bw * 0.74 + u * 1.5, y - u * 0.7, u * 0.14, u * 0.7, roof);
    rr(c, x + bw * 0.74 - u * 0.2, y - u * 2.1, u * 2.05, u * 1.45, u * 0.2); c.fillStyle = '#5b1c2f'; c.fill();
    c.fillStyle = roof; c.beginPath(); c.moveTo(x + bw * 0.74 - u * 0.35, y - u * 2.05); c.lineTo(x + bw * 0.74 + u * 0.82, y - u * 2.75); c.lineTo(x + bw * 0.74 + u * 2, y - u * 2.05); c.fill();
    box(c, x + bw * 0.45, y - u * 2.4, 2.5, u * 2.4, roof); for (const k of [2.2, 1.8, 1.4]) box(c, x + bw * 0.45 - u * 0.5, y - u * k, u, 2, roof);
    const wall = c.createLinearGradient(x, 0, x + bw, 0); wall.addColorStop(0, '#421326'); wall.addColorStop(1, '#6d2436');
    box(c, x, y, bw, ground - y, wall); box(c, x - u * 0.2, y - u * 0.25, bw + u * 0.4, u * 0.42, '#8a3341'); box(c, x + bw - u * 0.16, y, u * 0.16, ground - y, '#c65443');
    for (let r = 1; r < ROWS; r++) box(c, x, y + (r + 0.78) * u, bw, 1, '#2f0c1c88');
    // door
    const dx = x + bw / 2 - u * 0.7; box(c, dx, ground - u * 0.62, u * 1.4, u * 0.62, '#ffc95e'); box(c, dx + u * 0.66, ground - u * 0.62, u * 0.08, u * 0.62, '#421326');
    for (let r = 0; r < ROWS; r++) for (let k = 0; k < COLS; k++) windowAt(c, k, r);
    // street
    box(c, 0, ground, W, H - ground, '#341020'); box(c, 0, ground, W, 4, '#7d2634');
    const ts = u * 2.1;
    for (const f of [0.02, 0.075, 0.2, 0.83, 0.93, 0.985]) tree(c, W * f, ground + 3, ts * (0.8 + (f * 37 % 1) * 0.5));
    for (const f of [0.14, 0.4, 0.66, 0.88]) {
      const lx = W * f, lh = ts * 1.25; box(c, lx, ground - lh, 3, lh, '#250914'); box(c, lx, ground - lh, ts * 0.3, 3, '#250914');
      c.fillStyle = '#ffe08a'; c.beginPath(); c.arc(lx + ts * 0.3, ground - lh + 5, 5, 0, 7); c.fill();
      c.fillStyle = '#ffe08a22'; c.beginPath(); c.moveTo(lx + ts * 0.3, ground - lh + 5); c.lineTo(lx + ts * 0.3 - 26, ground); c.lineTo(lx + ts * 0.3 + 30, ground); c.fill();
    }
  }

  const spot = b => {
    const { sky, u, wide } = S, px = wide ? 62 : 48, s = wide ? 30 : 20;
    const home = { x: W - (wide ? 90 : 60) - (now - b.t - fly) * px, y: sky.y0 + (b.lane + 0.5) / 5 * (sky.y1 - sky.y0), s };
    const k = b.from ? Math.min(1, (now - b.t) / fly) : 1;
    if (k >= 1) return home;
    const e = 1 - Math.pow(1 - k, 3), fx = S.x + (b.from[0] + 1.35) * u, fy = S.y + (b.from[1] + 1.3) * u;
    return { x: fx + (home.x - fx) * e, y: fy + (home.y - fy) * (1 - Math.pow(1 - e, 1.6)), s: u * 0.75 + (s - u * 0.75) * e, up: true };
  };

  function draw() {
    if (!back) return;
    g.save(); g.setTransform(1, 0, 0, 1, 0, 0); g.drawImage(back, 0, 0); g.restore();
    const x0 = S.sky.x0, fade = p => Math.max(0, Math.min(1, (p.x - x0) / 90));
    const pts = new Map(dag.blocks.map(b => [b, spot(b)]));
    g.lineWidth = 2; g.strokeStyle = '#5b1526';
    for (const [b, p] of pts) if (!p.up) for (const q of b.parents) {
      const o = pts.get(q); if (!o) continue;
      g.globalAlpha = fade(o) * 0.8; if (!g.globalAlpha) continue;
      const m = (p.x + o.x) / 2; g.beginPath(); g.moveTo(p.x, p.y); g.bezierCurveTo(m, p.y, m, o.y, o.x, o.y); g.stroke();
    }
    for (const [b, p] of pts) {
      g.globalAlpha = p.up ? 1 : fade(p); if (!g.globalAlpha) continue;
      const s = p.s, d = s * 0.16;
      g.fillStyle = '#5b1526'; rr(g, p.x - s / 2 + d, p.y - s / 2 + d, s, s, s * 0.14); g.fill();
      g.fillStyle = '#ffeeb0'; rr(g, p.x - s / 2, p.y - s / 2, s, s, s * 0.14); g.fill();
      g.fillStyle = '#f0592f'; const q = s * 0.2;
      if (b.id % 2) g.fillRect(p.x - q / 2, p.y - s * 0.27, q, s * 0.54);
      else { g.lineWidth = s * 0.13; g.strokeStyle = '#f0592f'; g.strokeRect(p.x - q, p.y - s * 0.23, q * 2, s * 0.46); g.lineWidth = 2; g.strokeStyle = '#5b1526'; }
    }
    g.globalAlpha = 1;
  }

  function mine(from) {
    const b = dag.add(now); b.from = from;
    if (dag.blocks.length > 60) { const cut = dag.blocks.shift(); for (const o of dag.blocks) { o.parents = o.parents.filter(p => p !== cut); if (o.best === cut) o.best = null; } }
  }
  function tick(ms) {
    raf = 0;
    const dt = Math.min(0.05, (ms - last) / 1000 || 0); last = ms; now += dt;
    if (now >= next) {
      const on = []; for (let r = 0; r < ROWS; r++) for (let c = 0; c < COLS; c++) if (lit[r][c]) on.push([c, r]);
      if (on.length) mine(on[Math.floor(rnd() * on.length)]);
      next = now + 0.05 + gap(rnd) * 0.95;
    }
    draw(); go();
  }
  const go = () => { if (playing && visible && !raf) raf = requestAnimationFrame(tick); };
  const btn = $('pause'), say = () => { btn.textContent = playing ? 'Pause animation' : 'Play animation'; };
  btn.addEventListener('click', () => { playing = !playing; say(); go(); });
  cv.addEventListener('click', e => {
    const r = cv.getBoundingClientRect(), c = Math.floor((e.clientX - r.left - S.x) / S.u - 0.85), w = Math.floor((e.clientY - r.top - S.y) / S.u - 0.75);
    if (!lit[w] || c < 0 || c >= COLS) return;
    lit[w][c] = !lit[w][c];
    const b = back.getContext('2d'); windowAt(b, c, w);
    if (lit[w][c] && playing) mine([c, w]);
    draw();
  });
  new IntersectionObserver(es => { visible = es[0].isIntersecting; go(); }).observe(hero);
  const heroSize = new ResizeObserver(layout); heroSize.observe(hero); heroSize.observe($('intro'));
  say(); go();
}

/* ---------- Mining: blocks per miner ---------- */
{
  const input = $('miners');
  const draw = () => {
    const raw = Math.pow(10, input.value / 10), step = Math.pow(10, Math.floor(Math.log10(raw * 1.0001)) - 1);
    const n = Math.round(raw / step) * step, perDay = 86400 / n, month = perDay < 3, count = month ? perDay * 30 : perDay;
    $('minersOut').textContent = fmt(n);
    input.setAttribute('aria-valuetext', fmt(n) + ' miners');
    $('found').textContent = count < 20 ? fmt(count, 1) : fmt(count);
    $('foundUnit').textContent = `blocks a ${month ? 'month' : 'day'} for each of them, on average, without joining a pool`;
    $('dayNote').textContent = `An example ${month ? 'month' : 'day'} for one miner. Each lit mark is a block found.`;
    const r = seeded(77);
    $('day').innerHTML = Array.from({ length: Math.round(count) }, () => `<i style="left:${(1 + r() * 98).toFixed(2)}%"></i>`).join('');
  };
  input.addEventListener('input', draw); draw();
}

/* ---------- Blocks: DAG against single chain ---------- */
{
  const svg = $('dag'); let chain = false;
  const draw = () => {
    const d = $('delay').value / 10, w = svg.clientWidth, h = svg.clientHeight, px = w < 600 ? 40 : 62, span = w / px, r = seeded(12), dag = new Dag(r, d);
    for (let t = -8; t < span - 0.7; t += Math.max(0.12, gap(r))) dag.add(t);
    const s = w < 600 ? 20 : 28, X = b => (b.t + 0.2) * px, Y = b => (b.lane + 0.5) / 5 * (h - 30) + 15;
    const main = new Set(); for (let b = dag.blocks.reduce((a, c) => c.h > a.h ? c : a); b; b = b.best) main.add(b);
    let links = '', boxes = '', shown = 0, lost = 0;
    for (const b of dag.blocks) {
      const off = chain && !main.has(b);
      if (X(b) > 0) { shown++; lost += off; }
      for (const p of chain ? [b.best].filter(Boolean) : b.parents) {
        const m = (X(b) + X(p)) / 2; links += `<path class="${off ? 'off' : ''}" d="M${X(b)} ${Y(b)}C${m} ${Y(b)} ${m} ${Y(p)} ${X(p)} ${Y(p)}"/>`;
      }
      boxes += `<rect class="${off ? 'off' : ''}" x="${X(b) - s / 2}" y="${Y(b) - s / 2}" width="${s}" height="${s}" rx="4"/>`;
    }
    svg.innerHTML = links + boxes;
    $('delayOut').textContent = d.toFixed(1) + ' s';
    $('coll').textContent = Math.round((1 - Math.exp(-d)) * 100) + '%';
    $('dagSay').textContent = chain ? `Simulated: ${lost} of ${shown} blocks thrown away` : `Simulated: all ${shown} blocks kept`;
    $('mDag').setAttribute('aria-pressed', !chain); $('mChain').setAttribute('aria-pressed', chain);
  };
  $('mDag').addEventListener('click', () => { chain = false; draw(); });
  $('mChain').addEventListener('click', () => { chain = true; draw(); });
  $('delay').addEventListener('input', draw);
  const dagSize = new ResizeObserver(draw); dagSize.observe(svg);
}

/* ---------- Quantum: which key is in use ---------- */
{
  const set = broke => {
    $('locks').classList.toggle('broke', broke);
    $('qNorm').setAttribute('aria-pressed', !broke); $('qBroke').setAttribute('aria-pressed', broke);
    $('qNote').textContent = broke
      ? 'The limit: coins could be stolen between the break and the switch-off. Wallets will use a new address each time, which keeps public keys hidden until they are needed.'
      : 'The address commits to both keys from the start, so the backup is ready without its owner doing anything.';
  };
  $('qNorm').addEventListener('click', () => set(false)); $('qBroke').addEventListener('click', () => set(true)); set(false);
}

/* ---------- Speed: calculated payments per second ---------- */
{
  const rows = [['ML-DSA-87, the highest level, chosen for 0101', 135, 541], ['ML-DSA-65, middle level', 184, 737], ['ML-DSA-44, lowest level', 256, 1026]];
  $('speedBars').innerHTML = rows.map((r, i) => `<div class="${i ? '' : 'hot'}"><span>${r[0]}</span><i></i><b></b></div>`).join('');
  const set = k => {
    [...$('speedBars').children].forEach((el, i) => { el.children[1].style.setProperty('--w', rows[i][k] / 1026 * 100 + '%'); el.children[2].textContent = fmt(rows[i][k]); });
    $('bHome').setAttribute('aria-pressed', k === 1); $('bFast').setAttribute('aria-pressed', k === 2);
  };
  $('bHome').addEventListener('click', () => set(1)); $('bFast').addEventListener('click', () => set(2)); set(1);
}

/* ---------- Supply: each period is half of what is left ---------- */
{
  const ERA = 125e6, YEAR = 31557600, N = 11, parts = [];
  let x = 0, y = 0, w = 100, h = 100;
  for (let i = 0; i < N; i++) {
    if (i === N - 1) parts.push([x, y, w, h]);
    else if (i % 2 === 0) { parts.push([x, y, w / 2, h]); x += w / 2; w /= 2; }
    else { parts.push([x, y, w, h / 2]); y += h / 2; h /= 2; }
  }
  $('map').innerHTML = parts.map((p, i) => `<div style="left:${p[0]}%;top:${p[1]}%;width:${p[2]}%;height:${p[3]}%"><p><i></i>${i < 4 ? `<span><b>${84 / 2 ** i}</b>per block</span>` : ''}</p></div>`).join('');
  const draw = () => {
    const yr = +$('year').value, blocks = yr * YEAR, era = Math.floor(blocks / ERA);
    let total = 0;
    for (let i = 0; i <= era; i++) total += Math.min(ERA, blocks - i * ERA) * 84 / 2 ** i;
    [...$('map').children].forEach((el, i) => {
      const k = Math.max(0, Math.min(1, blocks / ERA - i));
      el.className = k >= 1 ? 'past' : i === era ? 'now' : '';
      el.querySelector('i').style.height = k * 100 + '%';
    });
    $('yearOut').textContent = yr === 1 ? '1 year' : yr + ' years';
    $('mined').textContent = fmt(total / 1e9, 2);
    $('share').textContent = fmt(total / 21e9 * 100, 1) + '%';
    $('reward').textContent = +(84 / 2 ** era).toFixed(3);
  };
  $('year').addEventListener('input', draw); draw();
}

/* ---------- Roadmap: a saved copy, refreshed from GitHub when reachable ---------- */
{
  const saved = `## 1. Core rules
- [x] Keys, addresses, payments, supply schedule and single-block checks
- [x] RandomX v2 mining hash with 0101's own settings, including how the key changes over time
- [x] Block ordering (GHOSTDAG) for a graph of parallel blocks
- [x] Difficulty adjustment after every block, and timestamp rules
- [x] Chain state: apply and undo blocks in order, coinbase amounts from the reward index, unique coinbase ids
- [x] Finality: how old a block can be before it can no longer be merged or reordered
- [x] Freeze the header format: a quick check of the mining work before the slow one, and a hash of the unspent coins for new nodes
- [x] Genesis blocks for the local and test networks. The test network's own is made by whoever starts it
## 2. Local network
- [x] Block and state storage on disk that survives a crash, updating the hash of the unspent coins without rereading them all
- [x] Limit how many new coins a block can create, so that a flood of tiny payments cannot overwhelm home computers
- [x] Pool of waiting payments, with fee rules
- [x] Encrypted connections between nodes using ML-KEM-1024
- [x] Sharing blocks and payments, and catching up after being offline
- [x] Node program with a local control interface
- [x] Keep only recent block headers in memory, so that memory use does not grow with the chain
- [x] Simulated attacks: withheld blocks, network splits, floods of junk, false difficulty
## 3. Wallet and miner
- [x] Wallet: backup phrase, sending, receiving, balance
- [x] Miner program
- [x] Windows, macOS and Linux builds, tried out on every change
- [x] One program with a window that runs the node, the wallet and the miner, for people who do not use a terminal
- [x] Discarding old signatures to save disk space
- [x] Groundwork for a faster first sync: every node can offer the unspent coins as they were at a recent block, and a new one can check them and all headers without replaying payments
- [x] Faster first sync between nodes: compare the chains of several nodes, then download headers and coins
- [x] Discard old signatures by default. New nodes no longer need old blocks, so they are not sent without signatures either
## 4. Getting ready for a public test network
None of this starts one. Its coins will have no value.
- [x] A test network setting for the node, the wallet and the miner, with files of its own
- [x] Finding the first nodes without typing an address: a built-in list, tried only when no other node can be reached. It is empty until there are first nodes
- [x] Taking connections at home: ask the router to let them in, and make room for new nodes when all places are taken
- [x] The test network in the program with a window: join others, share blocks, and show how far the first sync is
- [x] Dress rehearsal on one computer: many real nodes with the delays and bandwidth of home connections, and full blocks for hours
- [x] Finding the first nodes without any servers: those that can be called are listed in the public address book of BitTorrent programs
- [x] Protecting the computer on Linux and macOS: the node runs apart from the wallet, with access only to its own folder and the network, so that a hole in it cannot reach anything else
- [x] The same protection on Windows
- [x] The same protection for people who mine: the miner is limited like the node, and works only on blocks that pay its owner
- [x] Protecting privacy: payments first travel quietly from node to node, so that it is hard to tell which one they came from
- [x] Writing less to the disk: new blocks are saved every ten seconds, not one by one
- [x] Enough places while few nodes can be called: each takes 96 connections, not 32
- [x] Connections between homes that nobody can call, because the others alone cannot pass on full blocks to everyone
- [x] Screen readers on Linux again, now that there is a fixed version of the library that they need
- [x] Coins for running a node: miners share 1% with those that keep theirs up to date, unless they turn that off
- [x] Nodes as simple as those of other coins: one command or button starts a network, an invitation lets others join, and every node takes calls. No privacy settings
- [x] Guide for people who want to run a node
## 5. Needs Kshot
- [x] Downloads of the test version for Windows, macOS and Linux
- [ ] Public testnet: start it with your own node, and invite a few people who mine from the start
- [ ] Independent security audit
- [ ] Legal advice, then launch`;
  const parse = md => {
    const out = [];
    for (const line of md.split('\n')) {
      const h = line.match(/^## (?:\d+\. )?(.+)/), i = line.match(/^- \[( |x)\] (.+)/i);
      if (h) out.push({ name: /^needs /i.test(h[1]) ? 'Test and launch' : h[1].trim(), items: [] });
      else if (i && out.length) out[out.length - 1].items.push({ done: i[1] !== ' ', text: i[2].trim() });
    }
    return out.filter(s => s.items.length);
  };
  const el = (tag, cls, text) => { const e = document.createElement(tag); if (cls) e.className = cls; if (text) e.textContent = text; return e; };
  const show = stages => {
    const all = stages.flatMap(s => s.items);
    $('roadSum').textContent = `So far, ${all.filter(i => i.done).length} of ${all.length} are done.`;
    $('road').replaceChildren(...stages.map(s => {
      const box = el('div'), meter = el('div', 'meter'), ul = el('ul');
      meter.setAttribute('aria-hidden', 'true');
      meter.append(...s.items.map(i => el('i', i.done ? 'y' : '')));
      ul.append(...s.items.map(i => { const li = el('li', i.done ? 'y' : ''); li.append(el('span', 'vh', i.done ? 'Done: ' : 'Not done: '), i.text); return li; }));
      box.append(el('h3', '', s.name), meter, ul);
      return box;
    }));
  };
  show(parse(saved));
  fetch('https://raw.githubusercontent.com/Kshot3000/0101/main/docs/ROADMAP.md')
    .then(r => r.ok ? r.text() : Promise.reject(new Error('Roadmap not available')))
    .then(md => {
      const s = parse(md);
      if (!s.length) return;
      show(s);
      $('roadNote').firstChild.textContent = 'Read just now from the project. See the ';
      $('roadNote').lastChild.textContent = '.';
    })
    .catch(() => {}); // The saved copy stays, with its date.
}

/* ---------- Copy button and footer ---------- */
{
  const b = $('copy');
  b.addEventListener('click', () => {
    // Browsers offer no clipboard on pages that are not served securely.
    const copied = navigator.clipboard ? navigator.clipboard.writeText($('cmd').textContent) : Promise.reject(new Error('No clipboard'));
    copied.then(() => 'Copied', () => 'Select the text to copy').then(t => { b.textContent = t; setTimeout(() => { b.textContent = 'Copy'; }, 2000); });
  });
  $('windows').innerHTML = Array.from({ length: 7 * COLS }, (_, i) => `<i class="${isDigit(i % COLS, Math.floor(i / COLS) + 2) ? 'y' : ''}"></i>`).join('');
}
}
