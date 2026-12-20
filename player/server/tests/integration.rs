#[path = "../../core/tests/common/mod.rs"]
mod common;
mod util;

#[path = "suite/admin.rs"]
mod admin;
#[path = "suite/api.rs"]
mod api;
#[path = "suite/catalog.rs"]
mod catalog;
#[path = "suite/evals.rs"]
mod evals;
#[path = "suite/flow.rs"]
mod flow;
#[path = "suite/interlock.rs"]
mod interlock;
#[path = "suite/manager.rs"]
mod manager;
#[path = "suite/markers.rs"]
mod markers;
#[path = "suite/navigation.rs"]
mod navigation;
#[path = "suite/prewarm.rs"]
mod prewarm;
#[path = "suite/recovery.rs"]
mod recovery;
#[path = "suite/scrub.rs"]
mod scrub;
#[path = "suite/stream.rs"]
mod stream;
#[path = "suite/transform.rs"]
mod transform;
#[path = "suite/v2.rs"]
mod v2;
#[path = "suite/watch.rs"]
mod watch;
