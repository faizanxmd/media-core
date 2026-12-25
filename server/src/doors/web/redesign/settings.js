// Settings, on one page.
function settings(m) {
  const O = {
      ...Object.fromEntries(Object.keys(MAP).map(g => [g, ['Any', ...Object.keys(MAP[g])]])),
      'Largest size': [...new Set(['Any', '25 GB', '40 GB', '60 GB', crit['Largest size']])],
    },
    u = [];
  const pd = PLAYS.map((p, i) => [p[0], i])
    .filter(p => p[0] <= 5000)
    .sort((a, b) => a[0] - b[0])
    .map(([p, i]) => {
      let x = (p / 5000) * 100,
        y = 0,
        n = 0;
      while (u.some(q => Math.abs(q[0] - x) < 1.4 && q[1] == y)) {
        if (++n > 6) {
          n = 0;
          x += 0.5;
        }
        y = (n % 2 ? 1 : -1) * Math.ceil(n / 2);
      }
      u.push([x, y]);
      return `<button class="${i == play ? 'sel' : ''}" data-play="${i}" aria-label="${p} ms" style="left:${x}%;top:${46 + y * 11.5}px"></button>`;
    })
    .join('');
  const med = PLAYS.map(p => p[0]).sort((a, b) => a - b)[PLAYS.length >> 1] / 1000,
    used = Object.values(own)
      .flatMap(o => o.c || [])
      .filter(c => c.sv)
      .reduce((s, c) => s + c.r.g, 0);
  m.innerHTML = `<div class="pg"><h1>Settings</h1>
  <section><h2>Rules for releases</h2><div>${Object.keys(O)
    .map(
      k =>
        `<div class="crit"><label for="c-${k}">${k}</label><select id="c-${k}" data-crit="${k}">${O[k].map(v => `<option${v == crit[k] ? ' selected' : ''}>${v}</option>`).join('')}</select>${crit[k] == 'Any' ? '<span></span>' : `<div class="seg"><button data-must="${k}" data-v="" aria-pressed="${!must[k]}">Prefer</button><button data-must="${k}" data-v="1" aria-pressed="${!!must[k]}">Must have</button></div>`}</div>`,
    )
    .join(
      '',
    )}<div class="crit"><span>New copies</span><div class="seg" style="grid-column:2/-1;justify-self:start"><button aria-pressed="${dest == 'tb'}" data-dest="tb">Stream from TorBox</button><button aria-pressed="${dest == 'sv'}" data-dest="sv">Save to server</button></div></div></div></section>
  <section><h2>Devices</h2><div>${devs.map((d, i) => `<div class="ln"><p>${d[0]}${d[1] ? `<small>${d[1]}</small>` : ''}</p>${d[0] == 'This browser' ? '' : button('Remove', `data-dev="${i}"`)}</div>`).join('')}</div></section>
  <section><h2>Storage</h2><div><div class="ln"><p>${gb(500 - used)} free on the server<small>${gb(used)} of films, 500 GB in all</small></p></div><div class="disk"><i style="width:${used / 5}%"></i></div><div class="ln"><p>20 GB kept for smooth playback</p></div><div class="ln"><p>Look for new and missing files</p>${button('Look now', 'data-busy="1"')}</div></div></section>
  <section><h2>Playback</h2><div><div class="ln"><p>Films usually start in ${med.toFixed(1)} seconds<small>${play < 0 ? `The last ${PLAYS.length} plays` : `${new Date(PLAYS[play][2] * 864e5).toLocaleDateString('en-GB', { day: 'numeric', month: 'long', timeZone: 'UTC' })}: ${(PLAYS[play][0] / 1000).toFixed(1)} seconds, ${PLAYS[play][1] || 'no'} ${PLAYS[play][1] == 1 ? 'pause' : 'pauses'}`}</small></p></div><div class="strip" style="--dot:var(--l)">${pd}</div><div class="axis" style="display:block"><div>${[0, 1, 2, 3, 4, 5].map(i => `<span style="left:${i * 20}%">${i}${i == 5 ? ' s' : ''}</span>`).join('')}</div></div></div></section>
  <section><h2>Connections</h2><div>${['TorBox', 'TMDB', 'DeepSeek'].map(x => `<div class="ln"><p>${x}</p>${key == x ? `<form class="kf" data-kf="${x}"><input id="key" type="password" placeholder="New key" aria-label="New ${x} key" autocomplete="off"><button class="b">Save</button></form>` : button('Change key', `data-key="${x}"`, 'x') + (x == 'DeepSeek' ? `<div class="seg"><button data-ai="1" aria-pressed="${ai}">On</button><button data-ai="" aria-pressed="${!ai}">Off</button></div>` : '')}</div>`).join('')}</div></section>
  <section><h2>Server</h2><div><div class="ln"><p>Version 0.1.0<small>Running for 3 days</small></p><span class="v">2.0.3 is out</span></div></div></section></div>`;
}
