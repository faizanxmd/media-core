// Only what needs the owner, then earlier problems.
function notesPage(m) {
  const bad = Object.keys(own)
    .filter(i => own[i].c?.some(c => c.bad))
    .map(titleById);
  m.innerHTML = `<div class="pg"><h1>Notifications</h1>${notes.pair ? `<div class="hot"><p>Bedroom TV wants to join<small>Check that it shows the same code</small></p><span class="code">K7M 4QX</span>${button('Allow as admin', 'data-pair="a"', 'x')}${button('Refuse', 'data-pair=""')}${button('Allow', 'data-pair="1"', 'b')}</div>` : ''}${bad.map(f => `<div class="hot"><p>${esc(f.t)} stopped saving<small>The server lost its connection to TorBox at 41%</small></p>${button('Open', `data-film="${f.id}"`)}${button('Try again', `data-retry="${f.id}"`, 'b')}</div>`).join('')}${!notes.pair && !bad.length ? '<h2 style="padding:6px 0 20px">Nothing needs you</h2>' : ''}
  <section><h2>Earlier</h2><div>${[
    ['Version 2.0.3 is out', 'You have 0.1.0', 'Today'],
    [`${titleById(2).t} lost TorBox while playing`, 'The server had no internet for a moment', 'Yesterday'],
    ["12 posters or details didn't load", 'TMDB was slow. They load again by themselves', 'Yesterday'],
  ]
    .map(x => `<div class="ln"><p>${x[0]}<small>${x[1]}</small></p><span class="v">${x[2]}</span></div>`)
    .join('')}</div></section></div>`;
}
