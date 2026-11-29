//! mcplay: Core Player on a desktop.
//!
//!   mcplay probe   <file|url>                  tracks, codecs, HDR, index
//!   mcplay packets <file|url> [track] [count]  packets in file order: track pts size key
//!   mcplay seek    <file|url> <seconds>...     where each seek lands and what comes next
//!   mcplay bench   <file|url>                  read every packet, report speed
//!   mcplay play    <file|url> [opts]           run the whole engine on simulated hardware
//!
//! A url may carry a key: MCPLAY_AUTH="Bearer …".

mod play;

use coreplayer::container;
use coreplayer::io::{self, HttpOptions};
use coreplayer::media::Kind;
use coreplayer::{Error, Us};
use std::process::exit;
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("");
    let res = match cmd {
        "probe" => probe(&args[1..]),
        "packets" => packets(&args[1..]),
        "seek" => seek(&args[1..]),
        "bench" => bench(&args[1..]),
        "play" => play::run(&args[1..]),
        _ => {
            eprintln!("usage: mcplay probe|packets|seek|bench|play <file|url> …");
            exit(2)
        }
    };
    if let Err(e) = res {
        eprintln!("mcplay: {e}");
        exit(1);
    }
}

pub fn http_options() -> HttpOptions {
    let mut o = HttpOptions::default();
    if let Ok(a) = std::env::var("MCPLAY_AUTH") {
        o.headers.push(("Authorization".into(), a));
    }
    o
}

pub fn open(uri: Option<&String>) -> coreplayer::Result<Box<dyn container::Demuxer>> {
    let uri = uri.ok_or_else(|| Error::malformed("no file given"))?;
    container::open(io::open(uri, http_options())?)
}

fn probe(a: &[String]) -> coreplayer::Result<()> {
    let t0 = Instant::now();
    let d = open(a.first())?;
    let opened = t0.elapsed();
    let i = d.info();
    println!(
        "container  {}  opened in {:.1} ms",
        i.container,
        opened.as_secs_f64() * 1e3
    );
    println!(
        "duration   {}",
        i.duration.map_or("?".into(), |d| d.to_string())
    );
    if let Some(t) = &i.title {
        println!("title      {t}");
    }
    println!("keyframes  {} indexed", d.keyframes().len());
    println!("chapters   {}", i.chapters.len());
    for t in &i.tracks {
        let mut line = format!(
            "track {:<2} {:<8} {:<7} {:<3} {:?}",
            t.id,
            format!("{:?}", t.kind),
            t.codec.label(),
            t.language,
            t.name
        );
        if let Some(v) = &t.video {
            line += &format!(
                "  {}x{} fps={:.3} color={}/{}/{} range={}",
                v.width,
                v.height,
                v.fps.unwrap_or(0.0),
                v.color.primaries,
                v.color.transfer,
                v.color.matrix,
                v.color.range
            );
            if let Some(h) = &v.hdr {
                line += &format!(" hdr10(max {} nits, cll {})", h.max_luminance, h.max_cll);
            }
            if let Some(dv) = &v.dovi {
                line += &format!(" DV {} level {}", dv.label(), dv.level);
            }
        }
        if let Some(au) = &t.audio {
            line += &format!("  {} Hz {} ch", au.sample_rate, au.channels);
        }
        let flags: Vec<&str> = [
            (t.default, "default"),
            (t.forced, "forced"),
            (t.hearing_impaired, "sdh"),
            (t.commentary, "commentary"),
        ]
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, n)| *n)
        .collect();
        if !flags.is_empty() {
            line += &format!("  [{}]", flags.join(","));
        }
        if t.delay != Us::ZERO {
            line += &format!(" delay={}", t.delay);
        }
        println!("{line}");
    }
    Ok(())
}

fn packets(a: &[String]) -> coreplayer::Result<()> {
    let mut d = open(a.first())?;
    let track: Option<u32> = a.get(1).and_then(|s| s.parse().ok());
    let count: usize = a.get(2).and_then(|s| s.parse().ok()).unwrap_or(usize::MAX);
    if let Some(t) = track {
        d.select(&[t]);
    }
    let mut n = 0;
    while n < count {
        match d.read() {
            Ok(p) => {
                println!(
                    "{} {} {} {}",
                    p.track,
                    p.pts.0,
                    p.data.len(),
                    if p.key { "K" } else { "_" }
                );
                n += 1;
            }
            Err(Error::Eof) => break,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn seek(a: &[String]) -> coreplayer::Result<()> {
    let mut d = open(a.first())?;
    let video = d.info().of_kind(Kind::Video).next().map(|t| t.id);
    for s in &a[1..] {
        let to = Us::from_secs_f64(s.parse().map_err(|_| Error::malformed("seconds"))?);
        let t0 = Instant::now();
        let at = d.seek(to)?;
        // The first video packet after the jump, and how long it took to get it.
        loop {
            let p = d.read()?;
            if Some(p.track) == video || video.is_none() {
                println!(
                    "seek {to} -> keyframe {at}  first video {} key={} in {:.1} ms",
                    p.pts,
                    p.key,
                    t0.elapsed().as_secs_f64() * 1e3
                );
                break;
            }
        }
    }
    Ok(())
}

fn bench(a: &[String]) -> coreplayer::Result<()> {
    let mut d = open(a.first())?;
    let t0 = Instant::now();
    let (mut n, mut bytes) = (0u64, 0u64);
    let mut per_track = vec![0u64; d.info().tracks.len()];
    let mut last = Us::ZERO;
    loop {
        match d.read() {
            Ok(p) => {
                n += 1;
                bytes += p.data.len() as u64;
                per_track[p.track as usize] += 1;
                last = last.max(p.pts);
            }
            Err(Error::Eof) => break,
            Err(e) => return Err(e),
        }
    }
    let s = t0.elapsed().as_secs_f64();
    println!(
        "{n} packets, {:.1} MB, last pts {last}, {:.1} s, {:.0} MB/s, per track {:?}",
        bytes as f64 / 1e6,
        s,
        bytes as f64 / 1e6 / s,
        per_track
    );
    Ok(())
}
