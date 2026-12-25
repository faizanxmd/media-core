// Made-up titles, releases and plays, so the design can be tried without a server.
// This file goes away once the pages read the real one.
//
// A title:   { id, t: name, y: year, m: minutes, by: director, x: more words to search in,
//              lg: original language, c: page colour, p: poster, r: releases }
//   a series adds { show: 1, se: [[season, episodes]], packs: { season: releases }, er: { season: releases of episode 1 } }
// A release: { n: file name, g: size in GB, k: kind (see KINDS), h: HDR, a: sound, l: languages, e: has English,
//              i: IMAX, o: open matte, q: ready at TorBox now, s: people sharing it, b: Mb/s }
// A copy:    { r: release, tb: at TorBox, sv: on the server, up: percent saved so far, paused, bad: saving stopped, wait: TorBox is fetching it }

let seed = 7;
const random = () => ((seed = (seed * 16807) % 2147483647) - 1) / 2147483646;
const oneOf = list => list[Math.floor(random() * list.length)];

function samplePoster(name, hue, art) {
  const sky = `hsl(${hue} 62% 46%)`,
    deep = `hsl(${(hue + 24) % 360} 58% 17%)`,
    light = `hsl(${(hue + 42) % 360} 88% 78%)`,
    mid = `hsl(${(hue + 340) % 360} 60% 32%)`;
  const shapes = [
    `<circle cx="200" cy="250" r="120" fill="${light}"/><path d="M0 390 130 270 230 360 310 290 400 380V600H0Z" fill="${deep}"/>`,
    `<path d="M200 60 340 420H60Z" fill="${light}"/><path d="M200 60 200 420H60Z" fill="${mid}"/><path d="M0 420H400V600H0Z" fill="${deep}"/>`,
    `<path d="M0 0H400V600H0Z" fill="${deep}"/>${[0, 1, 2, 3, 4].map(i => `<circle cx="200" cy="230" r="${190 - i * 38}" fill="${i % 2 ? deep : [light, 0, sky, 0, light][i]}"/>`).join('')}`,
    `${[0, 1, 2, 3, 4, 5].map(i => `<path d="M${i * 70 - 10} ${90 + ((i * 97) % 170)}h54V600h-54Z" fill="${i % 2 ? deep : mid}"/>`).join('')}<circle cx="300" cy="90" r="44" fill="${light}"/>`,
    `${[0, 1, 2, 3, 4, 5].map(i => `<path d="M0 ${210 + i * 42}q100-44 200 0t200 0V600H0Z" fill="${i % 2 ? mid : deep}" opacity="${0.45 + i * 0.1}"/>`).join('')}<circle cx="120" cy="130" r="62" fill="${light}"/>`,
    `<path d="M110 60h180v360H110Z" fill="${light}"/><path d="M200 60h90v360h-90Z" fill="${mid}"/><circle cx="184" cy="250" r="8" fill="${deep}"/><path d="M0 420H400V600H0Z" fill="${deep}"/>`,
  ][art];
  const lines = name.split(' ').reduce((out, word) => {
    const last = out[out.length - 1];
    if (last && (last + ' ' + word).length < 12) out[out.length - 1] = last + ' ' + word;
    else out.push(word);
    return out;
  }, []);
  const text = lines
    .map((line, i) => `<text x="28" y="${566 - (lines.length - 1 - i) * 46}">${line.replace(/&/g, '&amp;')}</text>`)
    .join('');
  return (
    'data:image/svg+xml,' +
    encodeURIComponent(
      `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 400 600"><path d="M0 0H400V600H0Z" fill="${sky}"/>${shapes}<g fill="#fff" font-family="Archivo,Arial,sans-serif" font-weight="800" font-size="46" letter-spacing="-1.5">${text}</g></svg>`,
    )
  );
}

function sampleReleases(name, year, minutes, count = 60) {
  const dotted = name.replace(/[^A-Za-z0-9 ]/g, '').replace(/ /g, '.');
  // How many of each kind, and between which sizes in GB for a two-hour film
  const kinds = [
    ['disc', 10, 48, 78],
    ['comp', 24, 4, 38],
    ['web', 13, 6, 30],
    ['enc', 5, 14, 34],
    ['hd', 8, 2, 14],
  ];
  const made = kinds.flatMap(([k, share, small, large]) =>
    Array.from({ length: Math.round((share * count) / 60) }, (_, i) => {
      const g = Math.round((small + (large - small) * random() ** (k === 'comp' ? 1.8 : 1)) * (minutes / 120) * 10) / 10;
      const h = k === 'hd' ? '' : i === 0 || random() < 0.5 ? 'Dolby Vision' : random() < 0.8 ? 'HDR' : '';
      const a =
        i === 0
          ? 'Atmos'
          : oneOf(k === 'disc' ? ['Atmos', 'TrueHD', 'DTS-HD', 'DTS:X'] : ['Atmos', 'Dolby Digital', 'Dolby Digital', 'AAC', '']);
      const imax = (k === 'web' && i < 4) || (k === 'enc' && random() < 0.5),
        dubbed = i > 1 && random() < 0.08;
      const n =
        [
          dotted,
          year,
          imax && 'IMAX',
          k === 'enc' && 'Encore',
          k === 'hd' ? '1080p' : '2160p',
          { disc: 'BluRay.REMUX', web: 'WEB-DL' }[k] || 'BluRay',
          { 'Dolby Vision': 'DV', HDR: 'HDR10' }[h],
          a.replace(/[ :]/g, '.'),
          dubbed && 'ITALIAN',
        ]
          .filter(Boolean)
          .join('.') + `-${oneOf(['SAMPLE', 'MADEUP', 'EXAMPLE', 'DEMO'])}${i}.mkv`;
      return {
        n,
        g,
        k,
        h,
        a,
        e: dubbed ? 0 : 1,
        l: dubbed ? ['Italian'] : random() < 0.2 ? ['English', 'French'] : ['English'],
        i: imax ? 1 : 0,
        o: 0,
        q: i < 2 || random() < 0.8 ? 1 : 0,
        s: Math.floor(random() ** 3 * 400) + 1,
        b: Math.round((g * 8590) / (minutes * 60)),
      };
    }),
  );
  return made;
}

const TITLES = [
  ['Copper Sky', 2024, 'Ada Moreno', 28, 0, 142],
  ['The Glass Ferry', 2004, 'Jon Aldous', 196, 4, 118],
  ['Paper Lanterns', 2000, 'Mei Tanaka', 352, 2, 98, 'Japanese'],
  ['Night Orchard', 2018, 'Ada Moreno', 262, 3, 117],
  ['Windmill Street', 2017, 'Per Lindqvist', 12, 1, 164],
  ['Low Tide', 2022, 'Rosa Whitcombe', 184, 5, 50],
  ['Second Winter', 2005, 'Jon Aldous', 214, 0, 157],
  ['A Map of Quiet Places', 2001, 'Mei Tanaka', 158, 4, 125, 'Japanese'],
  ['Velvet Static', 2017, 'Ike Brandt', 312, 2, 136],
  ['The Clockmaker', 2023, 'Ada Moreno', 20, 5, 180],
  ['Salt Harbour', 2002, 'Rosa Whitcombe', 172, 1, 161],
  ['Northbound 41', 2014, 'Per Lindqvist', 338, 3, 100],
  ['Interlight', 2019, 'Ada Moreno', 248, 1, 181],
  ['The Last Tram', 1999, 'Ike Brandt', 128, 3, 136],
  ['Harvest of Stars', 2010, 'Ada Moreno', 224, 0, 148],
  ['Marrow Hill', 2008, 'Jon Aldous', 92, 4, 122],
  ['Seven Umbrellas', 2016, 'Rosa Whitcombe', 48, 2, 109],
  ['The Tin Parade', 1995, 'Per Lindqvist', 4, 5, 170],
].map(([t, y, by, hue, art, m, lg = 'English'], i) => ({
  id: i + 1,
  t,
  y,
  m,
  by,
  x: by,
  lg,
  c: `hsl(${hue} 48% 17%)`,
  p: samplePoster(t, hue, art),
  r: sampleReleases(t, y, m),
}));

Object.assign(TITLES[5], {
  show: 1,
  se: [
    [1, 9],
    [2, 10],
  ],
  packs: { 1: sampleReleases('Low Tide S01', 2022, 300, 40), 2: sampleReleases('Low Tide S02', 2025, 330, 30) },
  er: { 1: sampleReleases('Low Tide S01E01', 2022, 50), 2: sampleReleases('Low Tide S02E01', 2025, 50) },
});

// How long each play took to start (ms), how often it paused, and the day (days since 1970)
const PLAYS = Array.from({ length: 70 }, (_, i) =>
  i ? [Math.round(200 + random() ** 4 * 4200), random() < 0.06 ? 1 : 0, 20790 + (i % 20)] : [1600, 0, 20811],
);

const sampleCopy = (id, n, more) => ({ c: [{ r: TITLES[id - 1].r[n], tb: 1, ...more }] });
const own = {
  1: sampleCopy(1, 0),
  2: sampleCopy(2, 0),
  3: sampleCopy(3, 0, { up: 62 }),
  4: sampleCopy(4, 10),
  5: sampleCopy(5, 0, { sv: 1 }),
  6: {},
  7: sampleCopy(7, 1, { up: 41, bad: 1 }),
  8: sampleCopy(8, 0),
  9: sampleCopy(9, 10, { sv: 1 }),
  10: sampleCopy(10, 0),
  11: sampleCopy(11, 0),
  12: sampleCopy(12, 0),
};
let order = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
