//! The network source against a small server on localhost that misbehaves on purpose:
//! connections dropped mid-body, or never answered at all.

use crate::common;

use common::*;
use playback::player::{Event, Options, Phase, Player};
use playback::sim::{SimConfig, SimPlatform};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
#[ignore = "slow soak"]
fn plays_over_a_flaky_network() {
    let clip = std::fs::read(MKV).unwrap();
    let server = serve(Arc::new(clip), Mood::Drops(48 << 10));
    let url = server.url.clone();
    let platform = Arc::new(SimPlatform::new(SimConfig::default()));
    let world = platform.world.clone();
    let errors = Arc::new(std::sync::Mutex::new(Vec::new()));
    let e = errors.clone();
    let opts = Options {
        http: small_cache(),
        ..Default::default()
    };
    let p = Player::open(
        &url,
        platform,
        Arc::new(move |ev: Event| {
            if let Event::Error { message, .. } = ev {
                e.lock().unwrap().push(message);
            }
        }),
        opts,
    );
    let end = Instant::now() + Duration::from_secs(10);
    while world.lock().unwrap().shown.len() < 48 {
        assert!(Instant::now() < end, "stuck: {:?}", p.snapshot());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(p.snapshot().phase, Some(Phase::Ready));
    assert!(
        errors.lock().unwrap().is_empty(),
        "{:?}",
        errors.lock().unwrap()
    );
}

#[test]
#[ignore = "slow soak"]
fn closing_never_waits_on_a_silent_server() {
    let server = serve(Arc::new(pattern(1 << 20)), Mood::Silent);
    let url = server.url.clone();
    let platform = Arc::new(SimPlatform::new(SimConfig::default()));
    let p = Player::open(&url, platform, Arc::new(|_e: Event| {}), Options::default());
    std::thread::sleep(Duration::from_millis(300));
    let t = Instant::now();
    drop(p);
    assert!(
        t.elapsed() < Duration::from_millis(300),
        "{:?}",
        t.elapsed()
    );
}
