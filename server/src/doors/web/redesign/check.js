// Clicks through every page. Open page.html#check and read the console.
if (location.hash == '#check')
  (() => {
    let N = 0;
    const q = s => document.querySelectorAll(s).length,
      c = s => {
        const e = document.querySelector(s);
        if (!e) throw Error('missing ' + s);
        e.click();
      },
      M = () => byId('m').textContent,
      ok = (n, x) => {
        N++;
        x || console.error('FAIL ' + n);
      },
      ask = s => {
        byId('ask').value = s;
        byId('af').requestSubmit();
      };
    try {
      ok('12 posters', q('.wall img') == 12);
      ok('no words on shelf', M().trim() == 'Films');
      ok('only posters are buttons', q('main button') == 12);
      go(['film', 11]);
      c('[data-do=del]');
      ok('deleted, back on shelf', page[0] == 'films' && q('.wall img') == 11 && !byId('u').hidden);
      c('[data-undo]');
      ok('undo', q('.own') == 1 && order.length == 12 && order[10] == 11);
      go(['film', 7]);
      ok('stopped', M().includes('Stopped at 41%'));
      c('[data-retry]');
      ok('resumes', M().includes('Saving to the server, 41%') && q('.prog') == 1 && byId('nn').textContent == '1');
      go(['film', 13]);
      ok('60', q('[data-dot]') == 60);
      ok('best', q('.best') == 1);
      let n = q('.no');
      c('[data-rule=dv]');
      ok('fade', q('.no') > n);
      ask('under 25 gb, imax');
      ok('sentence', rule.max == 25 && rule.im);
      go(['films']);
      go(['film', 13]);
      ok('rules remembered', rule.max == 25);
      ask('zzzz');
      ok('none', q('.best') == 0);
      c('[data-rule=name]');
      for (const k of ['max', 'im', 'dv']) c(`[data-rule=${k}]`);
      c('[data-dot="4"]');
      ok('facts', q('.files .facts') == 1);
      dest = 'sv';
      c('.best [data-get]');
      ok('saving', M().includes('server, 0%'));
      ok('on shelf', order[0] == 13);
      c('[data-do=pause]');
      ok('paused', M().includes('Paused at 0%'));
      c('[data-do=stop]');
      ok('stopped', q('.prog') == 0);
      dest = 'tb';
      document.querySelectorAll('[data-get]')[1].click();
      ok('two', q('.also') == 1);
      c('[data-do=use]');
      c('.also [data-do=del]');
      ok('one left', q('.also') == 0 && own[13].c.length == 1);
      c('[data-undo]');
      ok('copy back', q('.also') == 1);
      c('[data-det]');
      ok('details', M().includes('Kept in'));
      c('[data-wrong="1"]');
      ok('wrong', M().includes('Which one'));
      c('.bar [data-wrong]');
      go(['film', 6]);
      ok('season', M().includes('All 9 episodes'));
      c('[data-delse]');
      ok('gone, still here', M().includes('No episodes') && order.length == 12);
      c('[data-undo]');
      ok('season back', M().includes('All 9'));
      c('[data-se="2"]');
      ok('season 2', M().includes('No episodes') && q('[data-dot]') > 5);
      c('[data-ep="3"]');
      ok('ep dots', q('[data-dot]') == 60);
      c('.best [data-get]');
      ok('1 of 10', M().includes('1 of 10 episodes'));
      const S = x => {
        byId('q').value = x;
        byId('q').dispatchEvent(new Event('input', { bubbles: true }));
        return q('.grid .f');
      };
      ok('moreno', S('moreno') >= 4);
      ok('typo', S('interligt') == 1);
      ok('no match', S('qqqq') == 0);
      ok('empty is films', S('') == 0 && page[0] == 'films');
      go(['notes']);
      c('.b[data-pair="1"]');
      ok('quiet', M().includes('Nothing needs you') && byId('nn').hidden);
      go(['settings']);
      ok('joined', M().includes('Bedroom TV'));
      c('[data-play="0"]');
      ok('play', M().includes('December: 1.6 seconds'));
      c('[data-key=TMDB]');
      ok('key box', q('#key') == 1);
      document.querySelector('.kf').requestSubmit();
      ok('key saved', q('#key') == 0);
      const ch = (k, v) => {
        const s = document.querySelector(`[data-crit="${k}"]`);
        s.value = v;
        s.dispatchEvent(new Event('change', { bubbles: true }));
      };
      ch('Sound', 'Lossless');
      go(['film', 14]);
      ok('prefer does not hide', !rule.los && q('.no') < 60);
      go(['settings']);
      c('[data-must=Sound][data-v="1"]');
      go(['film', 14]);
      ok('must hides', rule.los == 1 && q('[data-rule=los]') == 1);
      c('[data-rule=los]');
      c('[data-rule=at]');
      c('[data-keep]');
      ok('saved for all', crit.Sound == 'Atmos' && q('[data-keep]') == 0);
      for (const f of TITLES) go(['film', f.id]);
      ok('sideways', document.documentElement.scrollWidth <= innerWidth);
      go(['film', 5]);
      console.log(N + ' checks done');
    } catch (e) {
      console.log('FAIL ' + e.stack);
    }
  })();
