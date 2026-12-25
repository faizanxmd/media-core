// The Films page (posters only) and search.
function films(m) {
  m.innerHTML = order.length
    ? `<h1 class="hid">Films</h1><div class="wall">${order
        .map(titleById)
        .map(f => `<button data-film="${f.id}" title="${esc(f.t)}"><img src="${f.p}" alt="${esc(f.t)}"></button>`)
        .join('')}</div>`
    : '<h2 class="none">No films</h2>';
}
const plain = s =>
    s
      .normalize('NFD')
      .toLowerCase()
      .replace(/[^a-z0-9 ]/g, ''),
  near = (a, b) => {
    if (a.length < 5 || Math.abs(a.length - b.length) > 1) return 0;
    let i = 0,
      x = a.length,
      y = b.length;
    while (i < x && i < y && a[i] == b[i]) i++;
    while (x > i && y > i && a[x - 1] == b[y - 1]) (x--, y--);
    return Math.max(x, y) - i <= (x == y ? 2 : 1);
  };
function search(m, a) {
  if (byId('q').value != a && document.activeElement != byId('q')) byId('q').value = a;
  const W = plain(a).split(' ').filter(Boolean),
    sc = f => {
      const t = plain(f.t + ' ' + f.y),
        x = plain(f.x),
        T = t.split(' ');
      return W.every(w => t.includes(w))
        ? 3
        : W.every(w => (t + ' ' + x).includes(w))
          ? 2
          : W.every(w => [...T, ...x.split(' ')].some(z => near(w, z)))
            ? 1
            : 0;
    };
  const h = TITLES.map(f => [sc(f), f])
    .filter(z => z[0])
    .sort((p, q) => q[0] - p[0] || !!own[q[1].id] - !!own[p[1].id] || q[1].y - p[1].y)
    .map(z => z[1]);
  m.innerHTML = h.length ? `<div class="grid">${h.map(card).join('')}</div>` : '<h2 class="none">No match</h2>';
}
