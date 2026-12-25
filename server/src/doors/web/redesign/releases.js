// Releases as dots, placed by size in one row for each kind.
const passes = r =>
  Object.keys(RULES).every(k => !rule[k] || RULES[k][1](r)) &&
  (!rule.max || r.g < rule.max) &&
  (!name || r.n.toLowerCase().replace(/[._]/g, ' ').includes(name.toLowerCase()));
const factList = (l, wide) =>
  `<dl class="facts">${l
    .filter(x => x[1])
    .map(([k, v, w]) => `<div${w ? ' class="w"' : ''}><dt>${k}</dt><dd>${esc(v)}</dd></div>`)
    .join('')}</dl>`;
function plot(title, f, all, mine, verb) {
  const max = Math.max(20, Math.ceil(Math.max(...all.map(r => r.g)) / 20) * 20),
    rk = l => (pref.length ? l.slice().sort((a, b) => pref.filter(p => p(b)).length - pref.filter(p => p(a)).length) : l),
    ok = rk(all.filter(passes)),
    top = mine ? null : ok[0];
  const rows = Object.keys(KINDS)
    .map(k => {
      const L = all.filter(r => r.k == k);
      if (!L.length) return '';
      const g = rk(L.filter(passes)),
        s = L.includes(sel[k]) ? sel[k] : g[0],
        used = [],
        b = top && L.includes(top);
      const dots = L.slice()
        .sort((a, c) => (c == s) - (a == s) || a.g - c.g)
        .map(r => {
          let x = (r.g / max) * 100,
            y = 0,
            n = 0;
          if (r != s)
            while (used.some(u => Math.abs(u[0] - x) < (u[2] ? 2.3 : 1.6) && (u[2] ? Math.abs(y) < 2 : u[1] == y))) {
              if (++n > 6) {
                n = 0;
                x += 0.8;
              }
              y = (n % 2 ? 1 : -1) * Math.ceil(n / 2);
            }
          used.push([x, y, r == s]);
          return `<button class="${r == s ? 'sel' : ''} ${passes(r) ? '' : 'no'} ${r.q ? '' : 'wait'}" style="left:${x}%;top:${46 + y * 11.5}px" data-dot="${all.indexOf(r)}" title="${esc(r.n)}, ${gb(r.g)}" aria-label="${esc(r.n)}, ${gb(r.g)}"></button>`;
        })
        .join('');
      return (
        `<div class="row ${b ? 'best' : ''}"><button data-open="${k}" aria-expanded="${open == k}"><strong>${KINDS[k]}</strong><small>${s ? esc(facts(s)) : 'None fit your rules'}</small></button><div class="strip">${dots}</div><div class="gb">${s ? `${Math.round(s.g)}<i>GB</i>` : ''}</div>${s ? `<button class="b ${b ? '' : 'q'}" data-get="${all.indexOf(s)}">${verb}</button>` : '<span></span>'}</div>` +
        (open == k
          ? `<div class="files">${
              s
                ? factList([
                    ['Picture', [s.k == 'hd' ? '1080p or less' : '4K', s.h].filter(Boolean).join(', ')],
                    ['Sound', s.a || 'Not in the name'],
                    ['Languages', s.l.join(', ') || 'Not in the name'],
                    ['Bitrate', s.b ? `about ${s.b} Mb/s` : ''],
                    ['Ready', s.q ? 'Now' : 'After TorBox fetches it'],
                    ['Shared by', s.s + ' people'],
                    ['File', s.n, 1],
                  ])
                : ''
            }${L.map(r => `<button class="n" data-dot="${all.indexOf(r)}" aria-current="${r == s}"><span>${esc(r.n)}</span><em>${gb(r.g)}</em></button>`).join('')}</div>`
          : '')
      );
    })
    .join('');
  const same = sig(rule) == sig(base),
    any = all.some(r => !r.q);
  return `<div class="rules"><h2>${title}</h2>${Object.keys(RULES)
    .filter((k, i) => i < 5 || rule[k])
    .map(k => `<button class="t" aria-pressed="${!!rule[k]}" data-rule="${k}">${RULES[k][0]}</button>`)
    .join(
      '',
    )}${rule.max ? `<button class="t" aria-pressed="true" data-rule="max">Under ${rule.max} GB</button>` : ''}${name ? `<button class="t" aria-pressed="true" data-rule="name">${esc(name)}</button>` : ''}<form id="af"><input id="ask" placeholder="Under 25 GB, IMAX" aria-label="Say what you want" autocomplete="off"></form></div>${rows}<div class="axis"><div>${[0, 1, 2, 3, 4].map(i => `<span style="left:${i * 25}%">${Math.round((max * i) / 4)}${i == 4 ? ' GB' : ''}</span>`).join('')}</div></div>
  <div class="note"><span>${ok.length} of ${all.length} fit your rules</span>${any ? '<span><i></i>TorBox has to fetch it first</span>' : ''}${same ? '' : button('Use these rules for every film', 'data-keep="1"', 'x')}</div>`;
}
