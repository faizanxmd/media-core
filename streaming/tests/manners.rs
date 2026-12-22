//! How much of the home line downloading leaves to the others at home.

use streaming::manners::Manners;

/// Plays seconds in which this much came in for us and for the others.
fn seconds(m: &mut Manners, from: u32, many: u32, ours: f64, others: f64, hurried: bool) -> f64 {
    for n in from..from + many {
        // What is ours comes wrapped.
        m.router_said(n as f64, 1.0, ours * 1.05 + others, ours, hurried);
    }
    (from + many - 1) as f64
}

#[test]
fn the_others_keep_what_they_use_and_some_room() {
    let mut m = Manners::default();
    let now = seconds(&mut m, 1, 8, 95.0, 0.0, true);
    let alone = m.limit(now, 0.0);
    // Alone, nearly everything, but enough left to see somebody come.
    assert!((94.0..97.0).contains(&alone), "{alone}");
    let now = seconds(&mut m, 9, 5, 70.0, 20.0, false);
    let shared = m.limit(now, 0.0);
    assert!((65.0..70.0).contains(&shared), "{shared}");
    // The film still gets what it needs to go on.
    assert_eq!(m.limit(now, 80.0), 80.0);
    // They left.
    let now = seconds(&mut m, 14, 5, 70.0, 0.0, false);
    assert_eq!(m.limit(now, 0.0), alone);
}

/// TorBox being slow for a moment is not somebody else at home.
#[test]
fn slow_replies_count_only_while_the_router_is_silent() {
    let mut m = Manners::default();
    let now = seconds(&mut m, 1, 8, 95.0, 0.0, true);
    let before = m.limit(now, 0.0);
    m.notice(now, 20.0, 80.0);
    for n in 1..5 {
        m.notice(now + n as f64, 400.0, 80.0);
    }
    assert_eq!(m.limit(now, 0.0), before);
    // The router is gone: back to what the replies say.
    let later = now + 60.0;
    assert_eq!(m.others(later), None);
    assert!(m.limit(later, 0.0) < 20.0);
}

/// Until downloading has gone at full speed once, nobody knows what the line can carry.
#[test]
fn an_unknown_line_is_not_guessed_at() {
    let mut m = Manners::default();
    let now = seconds(&mut m, 1, 20, 10.0, 0.0, false);
    assert_eq!(m.others(now), None);
    let now = seconds(&mut m, 21, 2, 50.0, 0.0, true);
    assert_eq!(m.others(now), None);
}
