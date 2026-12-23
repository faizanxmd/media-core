
/* ---------- accent and the opening ---------- */
function paletteData() { try { return JSON.parse($('palette').textContent); } catch { return {}; } }
let accentNow = 'Neutral';
function currentAccent() { return accentNow; }
// Only the reflection changes. Keep the launch mark and browser tab in Mulberry.
function applyAccent(palette, name) {
  if (!Object.hasOwn(palette, name)) name = 'Neutral';
  const p = palette[name];
  const colours = a => [...a.sky, ...a.water, ...a.halo, a.sun, a.reflection, a.film, a.glint, ...a.shadows];
  const target = colours(p);
  const replacements = new Map(colours(palette.Mulberry).map((hex, i) => [hex, target[i]]));
  const logo = $('studio').textContent.replace(/#([0-9a-f]{6})/g, (s, hex) => '#' + (replacements.get(hex) || hex));
  document.querySelectorAll('.lockup img').forEach(img => {
    img.src = 'data:image/svg+xml,' + encodeURIComponent(logo);
  });
  const style = document.documentElement.style;
  style.setProperty('--accent', '#' + p.accent);
  style.setProperty('--accent-rgb', p.accent.match(/../g).map(hex => parseInt(hex, 16)).join(','));
  accentNow = name;
  return name;
}
function setAccent(name) {
  const palette = paletteData();
  name = applyAccent(palette, name);
  try { localStorage.setItem('mc_accent', name); } catch {}
}
function initAppearance() {
  const palette = paletteData();
  $('favicon').href = 'data:image/svg+xml,' + encodeURIComponent($('horizon').textContent);
  let choice;
  try { choice = localStorage.getItem('mc_accent'); } catch {}
  applyAccent(palette, choice);
  $('findIcon').innerHTML = icon('search').replace(/^<span[^>]*>|<\/span>$/g, '');
  studioOpening().catch(() => {});
}

// Milliseconds from launch, shared with Android and Mac (brand/README.md).
const STUDIO = { ink: 200, push: [360, 980], letters: [400, 780], film: [760, 1340],
  through: 1160, hole: 1240, end: 1700 };

// Studio's O is at (727,59) in the 998 × 118 lockup. The film glides four
// pitches in the 0.9-scale inner glass before the aperture clears the diagonal.
function studioFrame(ctx, w, h, t, word, lens, film) {
  const ease = (a, b, time = t) => {
    const x = Math.max(0, Math.min(1, (time - a) / (b - a)));
    return x * x * (3 - 2 * x);
  };
  const push = ease(...STUDIO.push), through = ease(STUDIO.through, STUDIO.end);
  const width = Math.min(w * .69, h * 1.04), end = Math.hypot(w, h) / 2;
  const start = width * 47 / 998, stop = Math.min(w, h) * .318;
  const r = start * (stop / start) ** push * (end * 1.4 / stop) ** through;
  const x = w / 2 + width * 228 / 998 * (1 - push), y = h / 2;
  ctx.clearRect(0, 0, w, h);
  ctx.save();
  if (t > STUDIO.hole) {
    const hole = end * ease(STUDIO.hole, STUDIO.end);
    ctx.beginPath();
    ctx.rect(0, 0, w, h);
    ctx.moveTo(x + hole, y);
    ctx.arc(x, y, hole, 0, 2 * Math.PI, true);
    ctx.clip('evenodd');
  }
  ctx.fillStyle = '#0c0d10';
  ctx.fillRect(0, 0, w, h);
  ctx.translate(x, y);
  const ink = ease(0, STUDIO.ink), u = r / 47;
  ctx.globalAlpha = ink * (1 - ease(...STUDIO.letters));
  if (ctx.globalAlpha) ctx.drawImage(word, -727*u, -59*u, 998*u, 118*u);
  ctx.globalAlpha = ink;
  ctx.drawImage(lens, -1.05*r, -1.05*r, 2.1*r, 2.1*r);
  ctx.scale(.009*r, .009*r);
  // One glide of four pitches, so the holes never stop between steps.
  const travel = 104 * ease(...STUDIO.film);
  ctx.fillStyle = '#' + film;
  for (let i = -3; i <= 7; i++) {
    const dx = 26*i - travel, d = Math.abs(dx);
    if (d > 70) continue;
    ctx.globalAlpha = ink * (1 - ease(52,70,d)) * (.49 - .07*d/52);
    for (const dy of [-64,64]) {
      ctx.beginPath();
      ctx.roundRect(dx-5.7, dy-3.6, 11.4, 7.2, 1.8);
      ctx.fill();
    }
  }
  ctx.restore();
}

// Rasterise an SVG once. Drawing the SVG itself makes the browser re-render
// the vectors at a new size on every frame.
function studioBitmap(img, w, h) {
  const out = document.createElement('canvas');
  out.width = Math.round(w); out.height = Math.round(h);
  out.getContext('2d').drawImage(img, 0, 0, out.width, out.height);
  return out;
}

async function studioOpening() {
  if (matchMedia('(prefers-reduced-motion: reduce)').matches || document.hidden) return;
  const surface = document.createElement('canvas');
  const ctx = surface.getContext('2d');
  if (!ctx || !ctx.roundRect) return;
  const word = document.querySelector('.lockup img');
  const palette = paletteData();
  const target = palette[currentAccent()], base = palette.Mulberry;
  const lens = new Image();
  const stops = p => [...p.sky, ...p.water, ...p.halo, p.sun, p.reflection, p.glint, ...p.shadows];
  const colours = new Map(stops(base).map((v,i) => [v, stops(target)[i]]));
  const svg = $('horizon').textContent.replace(/<rect [^>]*width="11.4"[^>]*\/>/g, '')
    .replace(/#([0-9a-f]{6})/g, (m, hex) => '#' + (colours.get(hex) || hex))
    .replace('<svg ', '<svg width="840" height="840" ');
  lens.src = 'data:image/svg+xml,' + encodeURIComponent(svg);
  surface.setAttribute('aria-hidden', 'true');
  surface.style.cssText = 'position:fixed;inset:0;width:100%;height:100%;z-index:1000;background:#0c0d10';
  const finish = () => {
    surface.remove();
    document.removeEventListener('keydown', finish);
    removeEventListener('resize', measure);
  };
  let w = 0, h = 0;
  function measure() {
    const scale = Math.min(devicePixelRatio, 2);
    w = Math.round(innerWidth*scale); h = Math.round(innerHeight*scale);
  }
  measure();
  addEventListener('resize', measure);
  surface.onclick = finish;
  document.addEventListener('keydown', finish);
  document.body.append(surface);
  const timeout = setTimeout(finish, STUDIO.end + 1000);
  try {
    await Promise.all([word.decode(), lens.decode()]);
    // Three times the first width keeps the name sharp until it has mostly faded.
    const wordWidth = Math.min(4096, Math.max(1497, 3 * Math.min(w * .69, h * 1.04)));
    const wordBitmap = studioBitmap(word, wordWidth, wordWidth * 118 / 998);
    const lensBitmap = studioBitmap(lens, 840, 840);
    surface.style.background = 'transparent';
    let start;
    function frame(now) {
      start ??= now;
      if (!surface.isConnected || now - start >= STUDIO.end) {
        clearTimeout(timeout); finish(); return;
      }
      if (surface.width !== w || surface.height !== h) { surface.width = w; surface.height = h; }
      studioFrame(ctx, w, h, now-start, wordBitmap, lensBitmap, target.film);
      requestAnimationFrame(frame);
    }
    requestAnimationFrame(frame);
  } catch { finish(); }
}
