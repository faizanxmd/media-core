// Going between pages, and what every button does. Here the actions only change the sample data.
const hist = [];
const own2 = o => Object.fromEntries(Object.entries(o).map(([k, v]) => [k, v.c ? { ...v, c: [...v.c] } : { ...v }]));
function gone(t, f) {
  const a = own2(own),
    b = [...order],
    e = { ...eps },
    p = page;
  f();
  undo = {
    t,
    f() {
      for (const k in own) delete own[k];
      Object.assign(own, a);
      order = b;
      eps = e;
      page = p;
    },
  };
  clearTimeout(ut);
  ut = setTimeout(() => {
    undo = null;
    byId('u').hidden = true;
  }, 8000);
}
const drop = i => {
    delete own[i];
    order = order.filter(x => x != i);
  },
  add = i => {
    if (!order.includes(i)) order.unshift(i);
  };
setInterval(() => {
  const id = page[0] == 'film' && page[1];
  for (const i in own)
    (own[i].c || []).forEach((c, n) => {
      const w = where(c);
      if (c.wait && ++c.wait > 6) delete c.wait;
      else if (c.up != null && !c.bad && !c.paused && (c.up += 1.5) >= 100) {
        delete c.up;
        c.sv = 1;
      }
      const z = where(c);
      if (id == i && w != z) n || !z || !byId('pb') ? draw() : ((byId('pt').textContent = z), (byId('pb').style.width = c.up + '%'));
    });
}, 900);
function show(p, back) {
  if (!back) hist.push(page);
  page = p;
  sel = {};
  open = '';
  det = false;
  wrong = false;
  play = -1;
  key = '';
  name = '';
  rule = { ...(rules[p[1]] || base) };
  ep = 0;
  season = 1;
  draw();
  scrollTo(0, 0);
}
function go(p) {
  show(p);
  try {
    history.pushState(p, '');
  } catch {}
}
addEventListener('popstate', e => show(e.state || ['films'], 1));
addEventListener('click', e => {
  const b = e.target.closest('button');
  if (!b) return;
  const d = b.dataset,
    f = page[0] == 'film' && titleById(page[1]),
    o = f && own[f.id],
    c = d.c != null && own[d.id]?.c[d.c];
  if (d.go) return go([d.go]);
  if (d.film) return go(['film', +d.film]);
  if (d.undo) {
    undo.f();
    undo = null;
    return draw();
  }
  if (d.retry) {
    delete own[d.retry].c.find(c => c.bad).bad;
    return draw();
  }
  if (d.rule) {
    d.rule == 'name' ? (name = '') : d.rule == 'max' ? (rule.max = 0) : (rule[d.rule] = rule[d.rule] ? 0 : 1);
    if (rule.uhd && d.rule == 'uhd') rule.hd1 = 0;
    if (d.rule == 'dv') rule.h10 = rule.sdr = 0;
    keepFor();
  } else if (d.keep) {
    for (const g in MAP) {
      const h = Object.keys(MAP[g]).find(v => rule[MAP[g][v]]);
      if (h) {
        crit[g] = h;
        must[g] = 1;
      } else if (must[g]) crit[g] = 'Any';
    }
    if (rule.max) {
      crit['Largest size'] = rule.max + ' GB';
      must['Largest size'] = 1;
    } else if (must['Largest size']) crit['Largest size'] = 'Any';
    setBase();
    rules = {};
  } else if (d.dest) dest = d.dest;
  else if ('wrong' in d) wrong = !!d.wrong;
  else if (d.det) det = !det;
  else if (d.dot) {
    const all = list(f),
      r = all[d.dot];
    sel[r.k] = r;
    open = r.k;
  } else if (d.open) open = open == d.open ? '' : d.open;
  else if (d.se) {
    season = +d.se;
    ep = 0;
    sel = {};
    open = '';
  } else if (d.ep != null) {
    ep = +d.ep;
    sel = {};
    open = '';
  } else if (d.delse)
    gone(`Deleted season ${season}`, () => {
      delete eps[season];
      if (!Object.keys(eps).length) drop(f.id);
    });
  else if (d.get) {
    if (f.show) {
      const n = f.se.find(s => s[0] == season)[1];
      eps[season] = ep ? [...new Set([...(eps[season] || []), ep])] : Array.from({ length: n }, (_, i) => i + 1);
      own[f.id] = {};
      add(f.id);
    } else {
      const r = f.r[d.get],
        n = { r, tb: 1 };
      add(f.id);
      if (!r.q) n.wait = 1;
      else if (dest == 'sv') n.up = 0;
      own[f.id] = { c: [n, ...(o?.c || []).filter(x => x.r != r)] };
    }
    open = '';
    sel = {};
    det = false;
    draw();
    return scrollTo(0, 0);
  } else if (d.do) {
    const l = own[d.id]?.c;
    ({
      save: () => (c.up = 0),
      pause: () => (c.paused = !c.paused),
      stop: () => {
        delete c.up;
        delete c.bad;
        delete c.paused;
      },
      rem: () => delete c.sv,
      use: () => {
        l.splice(+d.c, 1);
        l.unshift(c);
      },
      del: () =>
        gone(l.length > 1 ? `Deleted the ${gb(c.r.g)} copy` : `Deleted ${titleById(d.id).t}`, () => {
          l.splice(+d.c, 1);
          if (!l.length) {
            drop(+d.id);
            page = ['films'];
            scrollTo(0, 0);
          }
        }),
    })[d.do]();
  } else if ('pair' in d) {
    notes.pair = 0;
    if (d.pair) devs.push(['Bedroom TV', d.pair == 'a' ? 'Admin' : '']);
  } else if (d.dev) devs.splice(+d.dev, 1);
  else if ('ai' in d) ai = !!d.ai;
  else if (d.must) {
    must[d.must] = !!d.v;
    setBase();
  } else if (d.play) play = play == d.play ? -1 : +d.play;
  else if (d.key) {
    key = d.key;
    draw();
    return byId('key').focus();
  } else if (d.busy) {
    b.textContent = 'Up to date';
    return;
  } else return;
  draw();
});
const keepFor = () => {
  sel = {};
  rules[page[1]] = { ...rule };
};
addEventListener('change', e => {
  const k = e.target.dataset.crit;
  if (k) {
    crit[k] = e.target.value;
    setBase();
    draw();
  }
});
addEventListener('submit', e => {
  e.preventDefault();
  if (e.target.dataset.kf) {
    key = '';
    return draw();
  }
  let t = ' ' + byId('ask').value.toLowerCase() + ' ';
  t = t.replace(/(?:under|below|less than|max)?\s*(\d+)\s*gb/, (_, n) => ((rule.max = +n), ' '));
  for (const [k, re] of [
    ['dv', /dolby vision|\bdv\b/],
    ['at', /(dolby )?atmos/],
    ['en', /english/],
    ['im', /imax/],
    ['uhd', /4k|2160p/],
    ['hd1', /1080p?/],
    ['los', /lossless/],
    ['disc', /untouched( disc)?|remux/],
    ['om', /open matte/],
    ['h10', /hdr10/],
  ])
    t = t.replace(re, () => ((rule[k] = 1), k == 'hd1' ? (rule.uhd = 0) : 0, ' '));
  name =
    t
      .replace(/\b(and|with|only|in|the|prefer|require|must|have|under)\b|[,.]/g, ' ')
      .replace(/\s+/g, ' ')
      .trim() || name;
  byId('ask').value = '';
  keepFor();
  draw();
  byId('ask').focus();
});
addEventListener('input', e => {
  if (e.target.id == 'q') {
    const v = e.target.value.trim();
    page = v ? ['search', v] : ['films'];
    sel = {};
    draw();
    scrollTo(0, 0);
  }
});
addEventListener('keydown', e => {
  if (e.key == '/' && !/INPUT|SELECT/.test(e.target.tagName)) {
    e.preventDefault();
    byId('q').focus();
  }
  if (e.key == 'Escape' && page[0] != 'films') {
    e.target.blur();
    const p = hist.pop() || ['films'];
    show(p, 1);
  }
  if (e.key == 'Enter' && e.target.id == 'q') document.querySelector('.grid [data-film]')?.click();
});
draw();
