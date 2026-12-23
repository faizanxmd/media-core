//! The Android apps, as the build left them for this server to hand out.

use crate::doors::ask::{not_found, Answer, Ask};
use crate::doors::http::serve_file;

const APK: &str = "application/vnd.android.package-archive";

pub fn tv_app_version(ask: &Ask) -> Answer {
    app_file(ask, "media-core.json", "application/json")
}

pub fn tv_app(ask: &Ask) -> Answer {
    app_file(ask, "media-core.apk", APK)
}

pub fn phone_app_version(ask: &Ask) -> Answer {
    app_file(ask, "media-core-phone.json", "application/json")
}

pub fn phone_app(ask: &Ask) -> Answer {
    app_file(ask, "media-core-phone.apk", APK)
}

fn app_file(ask: &Ask, name: &str, mime: &str) -> Answer {
    let Some(state) = &ask.app.state else {
        return not_found();
    };
    let r = serve_file(ask.req, &state.join("app").join(name), mime);
    Ok(r.header_if_served("Cache-Control", "no-store"))
}
