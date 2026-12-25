// A title's page takes its colours from the poster.

export interface Tint {
  /** The page itself: dark enough for light text. */
  ground: string;
  /** What stands out on it. */
  light: string;
}

/** The poster's most telling colour, from its pixels (r, g, b, a and so on). Grey ones stay grey. */
export function tint(px: Uint8ClampedArray): Tint {
  const BINS = 24;
  const bins = Array.from({ length: BINS }, () => ({ weight: 0, a: 0, b: 0 }));
  const lin = (v: number) => ((v /= 255) <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4);
  let seen = 0;
  for (let i = 0; i + 3 < px.length; i += 4) {
    const [r, g, b] = [lin(px[i]!), lin(px[i + 1]!), lin(px[i + 2]!)];
    // Oklab: distances in it are about what the eye sees.
    const l = Math.cbrt(0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b);
    const m = Math.cbrt(0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b);
    const s = Math.cbrt(0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b);
    const A = 1.9779984951 * l - 2.428592205 * m + 0.4505937099 * s;
    const B = 0.0259040371 * l + 0.7827717662 * m - 0.808675766 * s;
    const chroma = Math.hypot(A, B);
    seen++;
    if (chroma < 0.03) continue;
    const bin = bins[Math.floor(((Math.atan2(B, A) / Math.PI + 1) / 2) * BINS) % BINS]!;
    bin.weight += chroma;
    bin.a += A;
    bin.b += B;
  }
  const best = bins.reduce((x, y) => (y.weight > x.weight ? y : x));
  if (best.weight < seen * 0.004) return { ground: 'oklch(0.19 0 0)', light: 'oklch(0.9 0 0)' };
  const hue = Math.round(((Math.atan2(best.b, best.a) * 180) / Math.PI + 360) % 360);
  return { ground: `oklch(0.2 0.028 ${hue})`, light: `oklch(0.87 0.08 ${hue})` };
}

/** The colours of a picture on the page. */
export function tintOf(img: HTMLImageElement): Tint | undefined {
  const canvas = document.createElement('canvas');
  const [w, h] = [24, 36];
  canvas.width = w;
  canvas.height = h;
  const ctx = canvas.getContext('2d', { willReadFrequently: true });
  try {
    ctx?.drawImage(img, 0, 0, w, h);
    return ctx ? tint(ctx.getImageData(0, 0, w, h).data) : undefined;
  } catch {
    return undefined;
  }
}
