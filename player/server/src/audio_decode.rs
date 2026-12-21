//! Sound the player can't play, decoded here to PCM as it streams (`Transform::AudioPcm`).
//!
//! A TV that can neither pass TrueHD or DTS-HD MA to the receiver nor decode it still plays
//! it: the server hands the track's packets to an `ffmpeg` child as a Matroska stream on its
//! stdin, and sends what comes out of its stdout, 16-bit little-endian PCM in the shape
//! `codec::pcm_params` gives, as the track's packets. The player's output takes them as they
//! are (`RawPcm`), with no decoder of its own.
//!
//! Times: the first packet fed after a seek is the start (`base`), and ffmpeg is told to
//! keep the sound in step with the packets' times from there (`aresample=async=1`, silence
//! where it couldn't decode, such as a TrueHD stream before its first major sync). So
//! sample `n` out plays at `base + n / rate`, exactly; the player trims to its target.
//!
//! One child per track and seek. A seek, a switch to another track or the end of the
//! connection drops it: dropping kills the child, waits for it (so no zombie is left) and
//! joins the two threads that move its bytes, whose pipes close with it.

use coreplayer::codec::audio::matroska_codec;
use coreplayer::codec::pcm_params_max;
use coreplayer::media::{AudioParams, Packet, Track, TrackId};
use coreplayer::{Error, Result, Us};
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The program used: `CORE_ENGINE_FFMPEG`, or `ffmpeg` on the PATH.
pub fn ffmpeg() -> String {
    std::env::var("CORE_ENGINE_FFMPEG").unwrap_or_else(|_| "ffmpeg".into())
}

/// Whether ffmpeg runs here (looked at once).
pub fn available() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        Command::new(ffmpeg())
            .arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// PCM packets are cut at most this long, so sound goes out in step with the pictures.
const CHUNK: Duration = Duration::from_millis(50);
const READ_SIZE: usize = 32 << 10;

/// Called from the reader thread when PCM is ready, to wake the sender.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// One track's decoding child.
pub struct PcmDecoder {
    track: TrackId,
    child: Child,
    input: Option<Sender<Vec<u8>>>,
    output: Receiver<Vec<u8>>,
    threads: Vec<JoinHandle<()>>,
    base: Us,
    params: AudioParams,
    frames_out: u64,
    partial: Vec<u8>,
    /// The child's stdout closed: everything it will make is in `output`.
    ended: bool,
    /// Packets fed, and PCM bytes made, for stats.
    pub fed: u64,
    pub bytes_out: u64,
}

/// The Matroska header: EBML, an open-ended Segment, microsecond timestamps, one track.
fn mkv_header(codec_id: &str, private: &[u8], a: &AudioParams) -> Vec<u8> {
    let mut ebml = Vec::new();
    uint(&mut ebml, 0x4286, 1); // EBMLVersion
    uint(&mut ebml, 0x42F7, 1); // EBMLReadVersion
    uint(&mut ebml, 0x42F2, 4); // EBMLMaxIDLength
    uint(&mut ebml, 0x42F3, 8); // EBMLMaxSizeLength
    element(&mut ebml, 0x4282, b"matroska"); // DocType
    uint(&mut ebml, 0x4287, 4); // DocTypeVersion
    uint(&mut ebml, 0x4285, 2); // DocTypeReadVersion
    let mut out = Vec::new();
    element(&mut out, 0x1A45_DFA3, &ebml);
    // Segment of unknown size: it goes on as long as the stream does.
    id(&mut out, 0x1853_8067);
    out.extend_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    let mut info = Vec::new();
    uint(&mut info, 0x2A_D7B1, 1000); // TimestampScale: 1 µs
    element(&mut info, 0x4D80, b"core-engine"); // MuxingApp
    element(&mut info, 0x5741, b"core-engine"); // WritingApp
    element(&mut out, 0x1549_A966, &info);
    let mut audio = Vec::new();
    if a.sample_rate > 0 {
        element(&mut audio, 0xB5, &(a.sample_rate as f64).to_be_bytes());
    }
    if a.channels > 0 {
        uint(&mut audio, 0x9F, a.channels as u64);
    }
    if a.bits > 0 {
        uint(&mut audio, 0x6264, a.bits as u64);
    }
    let mut entry = Vec::new();
    uint(&mut entry, 0xD7, 1); // TrackNumber
    uint(&mut entry, 0x73C5, 1); // TrackUID
    uint(&mut entry, 0x83, 2); // TrackType: audio
    element(&mut entry, 0x86, codec_id.as_bytes());
    if !private.is_empty() {
        element(&mut entry, 0x63A2, private);
    }
    element(&mut entry, 0xE1, &audio);
    let mut tracks = Vec::new();
    element(&mut tracks, 0xAE, &entry);
    element(&mut out, 0x1654_AE6B, &tracks);
    out
}

/// One packet as a Cluster holding one SimpleBlock, `at` µs after the start.
fn mkv_block(at: u64, data: &[u8]) -> Vec<u8> {
    let mut cluster = Vec::with_capacity(data.len() + 32);
    uint(&mut cluster, 0xE7, at); // Timestamp
    let mut block = Vec::with_capacity(data.len() + 4);
    block.push(0x81); // track 1
    block.extend_from_slice(&0i16.to_be_bytes());
    block.push(0x80); // keyframe
    block.extend_from_slice(data);
    element(&mut cluster, 0xA3, &block);
    let mut out = Vec::with_capacity(cluster.len() + 12);
    element(&mut out, 0x1F43_B675, &cluster);
    out
}

fn id(out: &mut Vec<u8>, id: u32) {
    let b = id.to_be_bytes();
    let skip = b.iter().take_while(|&&x| x == 0).count();
    out.extend_from_slice(&b[skip..]);
}

fn element(out: &mut Vec<u8>, eid: u32, body: &[u8]) {
    id(out, eid);
    // Sizes as 8-byte vints: always valid, never ambiguous.
    out.push(0x01);
    out.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
    out.extend_from_slice(body);
}

fn uint(out: &mut Vec<u8>, eid: u32, v: u64) {
    let b = v.to_be_bytes();
    let skip = b.iter().take_while(|&&x| x == 0).count().min(7);
    element(out, eid, &b[skip..]);
}

/// ffmpeg's name for the channel layout of `n` channels as `pcm_params` gives them.
fn layout(n: u16) -> &'static str {
    match n {
        1 => "mono",
        6 => "5.1",
        8 => "7.1",
        _ => "stereo",
    }
}

impl PcmDecoder {
    /// Starts decoding `t`, mixed down to at most `max_channels` (`pcm_params_max`), with its
    /// first packet at `base`. `wake` is called whenever PCM comes out.
    pub fn start(t: &Track, max_channels: u16, base: Us, wake: Wake) -> Result<PcmDecoder> {
        let (codec_id, private) = matroska_codec(t)
            .ok_or_else(|| Error::unsupported(format!("decoding {}", t.codec.label())))?;
        let src = t.audio.clone().unwrap_or_default();
        let params = pcm_params_max(&src, max_channels);
        let filter = format!(
            "aresample=async=1:min_hard_comp=0.01:first_pts=0,aformat=sample_fmts=s16:sample_rates={}:channel_layouts={}",
            params.sample_rate,
            layout(params.channels)
        );
        let mut child = Command::new(ffmpeg())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-probesize",
                "32",
                "-analyzeduration",
                "0",
                "-f",
                "matroska",
                "-i",
                "pipe:0",
                "-map",
                "0:a:0",
                "-af",
                &filter,
                "-f",
                "s16le",
                "-flush_packets",
                "1",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| Error::unsupported(format!("can't start {}: {e}", ffmpeg())))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::platform("ffmpeg without pipes"));
        };
        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>();
        let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>();
        let header = mkv_header(codec_id, &private, &src);
        let mut threads = Vec::new();
        let spawned = std::thread::Builder::new()
            .name("core-engine-pcm-in".into())
            .spawn(move || writer(stdin, header, in_rx))
            .map(|h| threads.push(h))
            .and_then(|()| {
                std::thread::Builder::new()
                    .name("core-engine-pcm-out".into())
                    .spawn(move || reader(stdout, out_tx, wake))
                    .map(|h| threads.push(h))
            });
        let mut d = PcmDecoder {
            track: t.id,
            child,
            input: Some(in_tx),
            output: out_rx,
            threads,
            base,
            params,
            frames_out: 0,
            partial: Vec::new(),
            ended: false,
            fed: 0,
            bytes_out: 0,
        };
        if let Err(e) = spawned {
            d.stop();
            return Err(Error::Io(e));
        }
        Ok(d)
    }

    pub fn track(&self) -> TrackId {
        self.track
    }

    pub fn params(&self) -> &AudioParams {
        &self.params
    }

    /// The child's process id (for tests that check it is gone).
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Hands one compressed packet to the decoder.
    pub fn feed(&mut self, p: &Packet) -> Result<()> {
        let at = (p.pts - self.base).0.max(0) as u64;
        let sent = self
            .input
            .as_ref()
            .is_some_and(|tx| tx.send(mkv_block(at, &p.data)).is_ok());
        if !sent {
            return Err(Error::platform("the sound decoder stopped"));
        }
        self.fed += 1;
        Ok(())
    }

    /// PCM made so far, as packets of whole frames, without waiting.
    pub fn take(&mut self) -> Vec<Packet> {
        loop {
            match self.output.try_recv() {
                Ok(b) => self.partial.extend_from_slice(&b),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.ended = true;
                    break;
                }
            }
        }
        self.cut()
    }

    /// No more input: waits (up to `limit`) for the child to finish, and returns the rest.
    pub fn finish(&mut self, limit: Duration) -> Vec<Packet> {
        self.input = None; // stdin closes once the writer has sent what it holds
        let until = Instant::now() + limit;
        while !self.ended {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match self.output.recv_timeout(left) {
                Ok(b) => self.partial.extend_from_slice(&b),
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => self.ended = true,
            }
        }
        self.cut()
    }

    fn cut(&mut self) -> Vec<Packet> {
        let fb = self.params.channels as usize * 2;
        let rate = self.params.sample_rate as u64;
        let max_frames = (rate * CHUNK.as_millis() as u64 / 1000).max(1) as usize;
        let whole = self.partial.len() / fb;
        let mut out = Vec::new();
        let mut at = 0;
        let mut left = whole;
        while left > 0 {
            let n = left.min(max_frames);
            let data = self.partial[at * fb..(at + n) * fb].to_vec();
            let pts = self.base + Us((self.frames_out as u128 * 1_000_000 / rate as u128) as i64);
            self.frames_out += n as u64;
            let end = self.base + Us((self.frames_out as u128 * 1_000_000 / rate as u128) as i64);
            self.bytes_out += data.len() as u64;
            out.push(Packet {
                track: self.track,
                pts,
                dts: None,
                duration: Some(end - pts),
                key: true,
                data,
                pos: 0,
            });
            at += n;
            left -= n;
        }
        self.partial.drain(..whole * fb);
        out
    }

    /// Stops the child and everything around it; safe to call twice.
    fn stop(&mut self) {
        self.input = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for PcmDecoder {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Writes the header, then every block it's handed, to the child's stdin; ends (closing it)
/// when the decoder lets go of its sender or the child is gone.
fn writer(mut stdin: ChildStdin, header: Vec<u8>, rx: Receiver<Vec<u8>>) {
    if stdin.write_all(&header).is_err() {
        return;
    }
    while let Ok(b) = rx.recv() {
        if stdin.write_all(&b).is_err() {
            return;
        }
    }
}

/// Moves the child's stdout into the channel until it closes.
fn reader(mut stdout: std::process::ChildStdout, tx: Sender<Vec<u8>>, wake: Wake) {
    let mut buf = vec![0u8; READ_SIZE];
    loop {
        match stdout.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
                wake();
            }
        }
    }
    drop(tx);
    wake();
}

#[cfg(test)]
mod tests {
    use super::*;
    use coreplayer::media::{Codec, Kind};

    #[test]
    fn ebml_sizes_and_ids() {
        let mut v = Vec::new();
        uint(&mut v, 0xD7, 1);
        assert_eq!(v, [0xD7, 0x01, 0, 0, 0, 0, 0, 0, 1, 1]);
        let mut v = Vec::new();
        uint(&mut v, 0x2A_D7B1, 0);
        assert_eq!(v[..3], [0x2A, 0xD7, 0xB1]);
        assert_eq!(v[3..], [1, 0, 0, 0, 0, 0, 0, 1, 0]);
        let b = mkv_block(0x0102, &[9, 9]);
        assert_eq!(b[..4], [0x1F, 0x43, 0xB6, 0x75]);
        assert!(b.ends_with(&[0x81, 0, 0, 0x80, 9, 9]));
    }

    fn ac3_track() -> Track {
        Track {
            id: 3,
            kind: Kind::Audio,
            codec: Codec::Ac3,
            codec_id: "A_AC3".into(),
            private: Arc::from(Vec::new()),
            language: "en".into(),
            name: String::new(),
            default: true,
            forced: false,
            hearing_impaired: false,
            commentary: false,
            video: None,
            audio: Some(AudioParams {
                sample_rate: 48_000,
                channels: 2,
                bits: 0,
            }),
        }
    }

    #[test]
    fn cuts_whole_frames_with_exact_times() {
        if !available() {
            return;
        }
        let mut d = PcmDecoder::start(&ac3_track(), 8, Us::from_secs(10), Arc::new(|| {})).unwrap();
        // 7 stereo frames and half of one: 7 frames out, the half waits.
        d.partial = vec![0u8; 4 * 7 + 2];
        let p = d.cut();
        assert_eq!(p.len(), 1);
        assert_eq!((p[0].pts, p[0].data.len()), (Us::from_secs(10), 28));
        assert_eq!(d.partial.len(), 2);
        // A second's worth comes in 50 ms packets, back to back.
        d.partial.extend(vec![0u8; 48_000 * 4 - 2]);
        let p = d.cut();
        assert_eq!(p.len(), 20);
        for w in p.windows(2) {
            assert_eq!(w[0].pts + w[0].duration.unwrap(), w[1].pts);
        }
        let last = p.last().unwrap();
        assert_eq!(
            last.pts + last.duration.unwrap(),
            Us::from_secs(11) + Us(7 * 1_000_000 / 48_000)
        );
    }

    #[test]
    fn surround_is_mixed_down_to_what_the_device_takes() {
        if !available() {
            return;
        }
        let mut t = ac3_track();
        t.audio = Some(AudioParams {
            sample_rate: 48_000,
            channels: 6,
            bits: 0,
        });
        let wake: Wake = Arc::new(|| {});
        let full = PcmDecoder::start(&t, 8, Us::ZERO, wake.clone()).unwrap();
        assert_eq!(full.params().channels, 6);
        let stereo = PcmDecoder::start(&t, 2, Us::ZERO, wake).unwrap();
        assert_eq!(stereo.params().channels, 2);
        // Cut in stereo frames: 4 bytes each.
        let mut stereo = stereo;
        stereo.partial = vec![0u8; 4 * 48];
        let p = stereo.cut();
        assert_eq!(p[0].duration, Some(Us(1_000)));
    }

    #[test]
    fn dropping_reaps_the_child() {
        if !available() {
            return;
        }
        let d = PcmDecoder::start(&ac3_track(), 8, Us::ZERO, Arc::new(|| {})).unwrap();
        let pid = d.pid();
        let exists = || {
            std::process::Command::new("ps")
                .args(["-p", &pid.to_string(), "-o", "pid="])
                .output()
                .unwrap()
                .status
                .success()
        };
        assert!(exists());
        drop(d);
        // Killed and waited for: not even a zombie is left.
        assert!(!exists());
    }

    #[test]
    fn sound_it_cant_decode_is_refused() {
        let mut t = ac3_track();
        t.codec = Codec::Other("A_WEIRD".into());
        assert!(PcmDecoder::start(&t, 8, Us::ZERO, Arc::new(|| {})).is_err());
    }
}
