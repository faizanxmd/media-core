//! The one way background work runs ffmpeg: at the lowest priority, on one thread, and
//! stopped the moment it is in the way.

use crate::playing::audio_decode;
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How often a running ffmpeg is checked on.
const POLL: Duration = Duration::from_millis(50);

/// ffmpeg behind everything else: processor (`nice`) and disk (`ionice`), where the system
/// has them.
pub fn quiet() -> Command {
    let polite: [&[&str]; 2] = [
        &["/usr/bin/nice", "-n", "19"],
        &["/usr/bin/ionice", "-c", "3"],
    ];
    let words = polite.into_iter().filter(|p| Path::new(p[0]).exists());
    let mut words = words.flatten();
    let mut c = match words.next() {
        Some(first) => {
            let mut c = Command::new(first);
            c.args(words).arg(audio_decode::ffmpeg());
            c
        }
        None => Command::new(audio_decode::ffmpeg()),
    };
    c.args(["-hide_banner", "-nostdin", "-threads", "1"]);
    c
}

/// Runs `cmd` to its end, with `input` on its stdin. None when `stop` ended it (or it never
/// began); an error when it can't start or takes longer than `limit`.
pub fn run(
    cmd: &mut Command,
    input: Option<Vec<u8>>,
    limit: Option<Duration>,
    stop: &dyn Fn() -> bool,
) -> Result<Option<Output>> {
    if stop() {
        return Ok(None);
    }
    let stdin = input.as_ref().map_or(Stdio::null(), |_| Stdio::piped());
    let mut child = cmd
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Fed and drained on threads of their own, so no full pipe can stall the others.
    let feeder = child.stdin.take().zip(input).map(|(mut pipe, input)| {
        // One that has seen enough closes the pipe: the write fails, which is fine.
        std::thread::spawn(move || drop(pipe.write_all(&input)))
    });
    let (out, err) = (drain(child.stdout.take()), drain(child.stderr.take()));
    let started = Instant::now();
    let ended = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(Some(status)),
            Err(e) => break Err(e),
            Ok(None) if stop() => break Ok(None),
            Ok(None) if limit.is_some_and(|l| started.elapsed() > l) => {
                break Err(Error::from(ErrorKind::TimedOut))
            }
            Ok(None) => std::thread::sleep(POLL),
        }
    };
    if !matches!(ended, Ok(Some(_))) {
        let _ = child.kill();
        let _ = child.wait();
    }
    if let Some(f) = feeder {
        let _ = f.join();
    }
    let (stdout, stderr) = (
        out.join().unwrap_or_default(),
        err.join().unwrap_or_default(),
    );
    Ok(ended?.map(|status| Output {
        status,
        stdout,
        stderr,
    }))
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut all = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut all);
        }
        all
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn a_running_program_stops_at_once_when_asked_or_out_of_time() {
        let asked = Cell::new(0);
        let stop = || asked.replace(asked.get() + 1) > 1;
        let began = Instant::now();
        let sleep = || {
            let mut c = Command::new("sleep");
            c.arg("30");
            c
        };
        assert!(run(&mut sleep(), None, None, &stop).unwrap().is_none());
        let limit = Some(Duration::from_millis(100));
        let late = run(&mut sleep(), None, limit, &|| false).unwrap_err();
        assert_eq!(late.kind(), ErrorKind::TimedOut);
        assert!(began.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn what_goes_in_comes_out_however_much_it_is() {
        let much = vec![7u8; 1 << 20];
        let mut cat = Command::new("cat");
        let out = run(&mut cat, Some(much.clone()), None, &|| false).unwrap();
        assert!(out.unwrap().stdout == much);
    }
}
