//! The Planner's thread: it gathers what the Planner needs to know and carries out what it says.

use super::state::{Job, Shared, State};
use super::{LOOK_EVERY, QUIET, QUIET_AT_MOST, REFUSED_FOR, SILENT};
use crate::fetcher;
use crate::film_store as store;
use crate::http::{asked_lately, Kept};
use crate::journal::Kind;
use crate::pieces::{Piece, PIECE};
use crate::planner::{self as decide, Coming, Order, Reader, Why, BIGGEST_BITE};
use shared::bytes::{abort, Who};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The Planner's thread: looks, asks what now, and hands out the orders. It ends when no film
/// is open.
pub(super) fn think(shared: Arc<Shared>) {
    let mut s = shared.lock();
    loop {
        while !s.ask {
            if s.films.is_empty() {
                s.planning = false;
                return;
            }
            // Whoever has to hold back may go on before long.
            let calm = s.jobs.is_empty()
                && s.films.values().all(|f| {
                    f.not_until.is_none()
                        && asked_lately(&f.link.url) * 2 < shared.cfg.requests_a_minute
                });
            let most = if calm {
                Duration::from_secs(2)
            } else {
                LOOK_EVERY
            };
            let began = Instant::now();
            s = shared.wait(&shared.think, s, most);
            if began.elapsed() >= most {
                break;
            }
        }
        s.ask = false;
        look(&shared, &mut s);
    }
}

fn look(shared: &Arc<Shared>, s: &mut State) {
    let now = Instant::now();
    let quiet_after = (s.line.reply * 3.0).clamp(QUIET.0, QUIET.1);
    for (id, f) in &mut s.films {
        let mut asking = s
            .jobs
            .iter()
            .filter(|j| j.film == *id && j.taken)
            .peekable();
        if asking.peek().is_some() {
            // A server can also die in the middle of its replies.
            if let Some(last) = asking
                .map(|j| j.sign)
                .max()
                .filter(|t| t.elapsed() > SILENT)
            {
                f.knocking.get_or_insert(last);
            }
            shared.leave_if_dead(*id, f);
        } else if f.not_until.is_none() {
            // Nobody is asking, and nobody is about to ask again.
            (f.knocking, f.knocks) = (None, 0);
        }
    }
    let mut went_quiet = Vec::new();
    for j in &mut s.jobs {
        // While nothing comes at all, each further try waits longer than the last: a server in
        // trouble isn't helped by more and more connections, and may shut us out for them.
        let knocks = s.films.get(&j.film).map_or(0, |f| f.knocks);
        let patience = (quiet_after * f64::from(1u32 << knocks.min(2))).min(QUIET_AT_MOST);
        // Once quiet it stays so until something arrives.
        let after = if j.quiet { quiet_after } else { patience };
        let quiet = j.taken && now.duration_since(j.sign).as_secs_f64() > after;
        if quiet && !j.quiet {
            went_quiet.push(j.film);
        }
        j.quiet = quiet;
    }
    for film in &went_quiet {
        if let Some(f) = s.films.get_mut(film) {
            f.upstream.timeouts += 1;
        }
    }
    went_quiet.sort_unstable();
    went_quiet.dedup();
    for film in &went_quiet {
        if let Some(f) = s.films.get_mut(film) {
            f.knocks += 1;
        }
    }

    let space = store::space(shared, s);
    let ids: Vec<u64> = s.films.keys().copied().collect();
    let readers: Vec<Vec<Reader>> = s
        .films
        .values()
        .map(|f| {
            let seats = f.readers.values().filter(|r| !r.cancelled && !f.gone);
            seats
                .map(|r| Reader {
                    who: r.who,
                    at: r.at,
                    asked: r.asked,
                    lead: f.lead(r),
                    short: f.runs_short(r),
                })
                .collect()
        })
        .collect();
    for f in s.films.values_mut() {
        f.not_until = f.not_until.filter(|t| *t > now);
        let refused = f.refused.take();
        f.refused = refused.filter(|(_, t)| t.elapsed() < REFUSED_FOR);
    }
    let films: Vec<decide::Film> = s
        .films
        .values()
        .zip(&readers)
        .map(|(f, readers)| decide::Film {
            map: &f.map,
            held: &f.pieces.held,
            loose: if space.on_disk && s.room.punch {
                &f.pieces.held
            } else {
                &f.pieces.in_memory
            },
            readers,
            landing: if f.gone { &[] } else { &f.landing },
            kept: f.kept,
            whole: f.kept || !space.on_disk || f.key.size <= shared.cfg.max_bytes,
            not_now: f.not_until.is_some() || f.refused.is_some(),
            open: Kept::count(&f.link.url),
            asked: asked_lately(&f.link.url) as f64 / shared.cfg.requests_a_minute as f64,
        })
        .collect();
    let coming: Vec<Coming> = s
        .jobs
        .iter()
        .map(|j| Coming {
            order: Order {
                // A film closed meanwhile is no longer in the list: nobody wants it.
                film: ids.binary_search(&j.film).unwrap_or(usize::MAX),
                pieces: j.pieces.clone(),
                why: j.why,
            },
            quiet: j.quiet,
        })
        .collect();
    // Waiting for a reply should take a fifth of a download's time, not most of it.
    let in_time = |secs: f64| secs * s.line.per_hand * 1e6 / 8.0 / PIECE as f64;
    let bite = in_time(s.line.reply) * 4.0;
    let meanwhile = in_time(s.line.hello).ceil();
    let plan = decide::plan(&decide::Home {
        films: &films,
        coming: &coming,
        hands: shared.cfg.hands,
        hands_per_film: shared.cfg.hands_per_film,
        // Two are enough while replies are quick; waiting for slow ones takes more.
        fill: 2 + (s.line.reply / 0.06).ceil() as usize,
        per_hand: s.line.per_hand,
        room: space.free,
        closed: space.closed,
        good_bite: (bite as Piece).clamp(1, BIGGEST_BITE),
        meanwhile: (meanwhile as Piece).clamp(1, BIGGEST_BITE),
    });
    let in_hand: Vec<f64> = films
        .iter()
        .map(|f| {
            let watching = f.readers.iter().filter(|r| r.who == Who::Watching);
            watching
                .filter_map(|r| Some(r.lead + decide::in_hand_at(f, r.at?)))
                .fold(f64::INFINITY, f64::min)
        })
        .collect();

    s.line.keep_up = plan.keep_up;
    if plan.fill != s.line.fill_told {
        s.line.fill_told = plan.fill;
        let text = format!(
            "connections bring {:.0} Mbps each, so {} may work at once for what is urgent",
            s.line.per_hand, plan.fill
        );
        let watched: Vec<u64> = (films.iter().zip(&ids))
            .filter(|(f, _)| f.readers.iter().any(|r| r.who == Who::Watching))
            .map(|(_, &id)| id)
            .collect();
        for id in watched {
            s.note(id, Kind::Decision, text.clone());
        }
    }
    for (job, why) in s.jobs.iter_mut().zip(&plan.now_for) {
        job.why = why.unwrap_or(job.why);
    }
    for (i, end) in plan.cut_short {
        s.jobs[i].pieces.end = end;
    }
    for &i in plan.call_off.iter().rev() {
        if let Some(sock) = s.jobs.remove(i).sock {
            abort(&sock);
        }
    }
    let dropped = !plan.drop.is_empty();
    for (film, piece) in plan.drop {
        if let Some(f) = s.films.get_mut(&ids[film]) {
            f.pieces.drop_piece(piece);
        }
    }
    if dropped {
        shared.write.notify_one();
    }
    let clock = s.clock();
    for order in plan.fetch {
        let film = ids[order.film];
        let id = s.next_id();
        let again = s
            .jobs
            .iter()
            .any(|j| j.film == film && j.quiet && j.pieces.contains(&order.pieces.start));
        let mut kept = None;
        if let Some(f) = s.films.get_mut(&film) {
            // The last open one is for whoever jumps next: what can wait opens another.
            let leave = usize::from(order.why > Why::Landing);
            if !again && Kept::count(&f.link.url) > leave {
                kept = Kept::claim(&f.link.url);
            }
            f.journal.fetching(clock, order.why, in_hand[order.film]);
            if again {
                f.upstream.fallbacks += 1;
                let text = "a connection went quiet, so another tries the same pieces";
                f.journal.note(clock, Kind::Trouble, text);
            }
        }
        s.jobs.push(Job {
            id,
            film,
            pieces: order.pieces,
            why: order.why,
            taken: false,
            kept,
            sock: None,
            sign: now,
            quiet: false,
        });
        fetcher::call_a_hand(shared, s);
    }
}
