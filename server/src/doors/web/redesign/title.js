// The page of one film or series.
function copyActs(f, i) {
  const c = own[f.id].c[i],
    d = `data-c="${i}" data-id="${f.id}"`;
  if (c.bad) return button('Give up', `data-do="stop" ${d}`, 'x') + button('Try again', `data-retry="${f.id}"`, 'b');
  if (c.up != null) return button('Cancel', `data-do="stop" ${d}`, 'x') + button(c.paused ? 'Resume' : 'Pause', `data-do="pause" ${d}`);
  if (c.wait) return button('Cancel', `data-do="del" ${d}`);
  return (
    (i ? button('Use this', `data-do="use" ${d}`) : button(det ? 'Hide details' : 'Details', 'data-det="1"', 'x')) +
    (c.tb && !c.sv
      ? button('Save to server', `data-do="save" ${d}`)
      : c.tb && c.sv
        ? button('Remove from server', `data-do="rem" ${d}`)
        : '') +
    button('Delete', `data-do="del" ${d}`)
  );
}
function copies(f) {
  const o = own[f.id];
  if (!o?.c) return ['', ''];
  const line = (c, i) => {
    const w = where(c),
      d = `${facts(c.r)}, ${gb(c.r.g)}`;
    return `<p>${i ? '' : '<span id="pt">'}${w || KINDS[c.r.k]}${i ? '' : '</span>'}<small>${w ? `${KINDS[c.r.k]}, ` : ''}${esc(d)}</small></p>${copyActs(f, i)}`;
  };
  const c = o.c[0];
  return [
    `<div class="own">${line(c, 0)}</div>${c.up != null ? `<div class="prog"><i id="pb" style="width:${c.up}%"></i></div>` : ''}`,
    o.c
      .slice(1)
      .map((c, i) => `<div class="also">${line(c, i + 1)}</div>`)
      .join('') +
      (det
        ? factList([
            ['Picture', [c.r.k == 'hd' ? '1080p' : '4K', c.r.h].filter(Boolean).join(', ')],
            ['Sound', c.r.a || 'Not in the name'],
            ['Bitrate', `${c.r.b} Mb/s`],
            ['Kept in', [c.sv ? 'Server' : '', c.tb ? 'TorBox' : ''].filter(Boolean).join(' and ')],
            ['File', c.r.n, 1],
          ]) + `<div class="wf">${button('Wrong film?', 'data-wrong="1"', 'x')}</div>`
        : ''),
  ];
}
const memo = {},
  eprel = (f, s, e) =>
    (memo[s + '.' + e] ??= e
      ? f.er[s].map(r => ({ ...r, n: r.n.replace(/(E)0?1(?!\d)/i, 'E' + String(e).padStart(2, '0')) }))
      : f.packs[s]);
const list = f => (f.show ? eprel(f, season, ep) : f.r);
function film(f) {
  const o = own[f.id],
    [a, b] = copies(f),
    se = f.show && f.se.find(s => s[0] == season);
  const h = f.show ? (eps[season] || []).length : 0;
  let body;
  if (wrong)
    body = `<div class="bar"><h2>Which one is it?</h2>${button('Cancel', 'data-wrong=""')}</div><div class="grid">${TITLES.filter(
      x => x != f && !x.show == !f.show,
    )
      .slice(0, 6)
      .map(x => `<button class="f" data-wrong=""><i><img src="${x.p}" alt=""></i><b>${esc(x.t)}</b><span>${x.y}</span></button>`)
      .join('')}</div>`;
  else {
    const has = f.show ? (ep ? (eps[season] || []).includes(ep) : h == se[1]) : !!o;
    const title = f.show ? (ep ? `Episode ${ep}` : `Season ${season}`) : o ? 'Other releases' : 'Releases',
      data = list(f);
    body = plot(title, f, data, has, has ? 'Switch' : 'Get');
  }
  byId('m').innerHTML =
    `<div class="top"><img src="${f.p}" alt=""><div><h1 class="${f.t.length < 24 ? 'sh' : ''}">${esc(f.t)}</h1><p class="meta"><span>${f.y}</span>${f.m && !f.show ? `<span>${Math.floor(f.m / 60)}h ${f.m % 60}m</span>` : ''}<span>${esc(f.by)}</span>${o && f.show ? button('Wrong series?', 'data-wrong="1"', 'x') : ''}</p>${f.show ? `<div class="own"><p>${h == se[1] ? `All ${h} episodes` : h ? `${h} of ${se[1]} episodes` : 'No episodes'}</p>${h ? button('Delete season', 'data-delse="1"') : ''}<div class="seg">${f.se.map(s => `<button data-se="${s[0]}" aria-pressed="${s[0] == season}">Season ${s[0]}</button>`).join('')}</div></div>` : a}</div></div>${b}${f.show ? `<div class="eps"><button class="all" data-ep="0" aria-pressed="${!ep}">Whole season</button>${Array.from({ length: se[1] }, (_, i) => `<button data-ep="${i + 1}" aria-pressed="${ep == i + 1}" class="${(eps[season] || []).includes(i + 1) ? 'has' : ''}" aria-label="Episode ${i + 1}">${i + 1}</button>`).join('')}</div>` : ''}${body}`;
}
