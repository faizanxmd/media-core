//! The manager's web page: one page with everything in it, also before pairing.

use crate::doors::ask::{Answer, Ask};
use crate::doors::http::Response;
use shared::json::Value;
use std::sync::LazyLock;

pub fn page(_: &Ask) -> Answer {
    let html = WEB_HTML.as_bytes().to_vec();
    let page = Response::new(200, "text/html; charset=utf-8", html);
    Ok(page.header("Cache-Control", "no-store"))
}

macro_rules! brand {
    ($file:expr) => {
        include_str!(concat!("../../../brand/", $file))
    };
}

/// The page's script, in the order the browser reads it. It is cut into files by subject,
/// but they share one scope, so they go back into one `<script>`. The downloads test reads
/// this list too.
const SCRIPT: &str = concat!(
    include_str!("web/helpers.js"),
    include_str!("web/gate.js"),
    include_str!("web/library.js"),
    include_str!("web/downloads.js"),
    include_str!("web/titles.js"),
    include_str!("web/title.js"),
    include_str!("web/releases.js"),
    include_str!("web/manage.js"),
    include_str!("web/settings.js"),
    include_str!("web/health.js"),
    include_str!("web/events.js"),
    include_str!("web/opening.js"),
    include_str!("web/start.js"),
);

static WEB_HTML: LazyLock<String> = LazyLock::new(|| {
    include_str!("web/page.html")
        .replace("<!-- style -->\n", include_str!("web/style.css"))
        .replace("<!-- script -->\n", SCRIPT)
        .replace("<!-- palette -->", brand!("palette.json"))
        .replace("<!-- horizon -->", brand!("horizon.svg"))
        .replace("<!-- studio -->", brand!("studio.svg"))
        .replace("<!-- icons -->", &icons().to_json())
});

/// The Contour symbols the page draws.
fn icons() -> Value {
    macro_rules! drawings {
        ($($folder:literal: $($name:literal = $file:literal)*;)*) => {
            [$($(($name, brand!(concat!("icons/contour/", $folder, "/", $file, ".svg"))),)*)*]
        };
    }
    let mut o = Value::obj();
    for (name, svg) in drawings! {
        "20": "add" = "add" "adjust" = "adjust" "back" = "back" "close" = "close"
            "computer" = "computer" "download" = "download" "downloaded" = "downloaded"
            "info" = "info" "link" = "link" "pause" = "pause" "phone" = "phone" "play" = "play"
            "refresh" = "refresh" "search" = "search" "server" = "server" "storage" = "storage"
            "tv" = "tv" "watched" = "watched";
        "quality": "q-sd" = "sd" "q-hd" = "hd" "q-fhd" = "fhd" "q-qhd" = "qhd" "q-4k" = "4k"
            "q-8k" = "8k" "m-dv" = "dolby-vision" "m-atmos" = "dolby-atmos"
            "m-truehd" = "dolby-truehd" "m-ddp" = "dolby-ddp" "m-dtshdma" = "dts-hd-ma"
            "m-dts" = "dts" "m-hdr10p" = "hdr10plus" "m-hdr10" = "hdr10" "m-bluray" = "bluray"
            "m-imax" = "imax";
    } {
        o.push(name, svg.trim());
    }
    o
}

#[cfg(test)]
mod tests {
    use super::WEB_HTML;

    #[test]
    fn manager_embeds_the_brand_before_pairing() {
        for (name, data) in [
            ("palette", brand!("palette.json")),
            ("studio", brand!("studio.svg")),
            ("horizon", brand!("horizon.svg")),
        ] {
            assert!(WEB_HTML.contains(&format!(r#"id="{name}">{data}</script>"#)));
        }
    }

    #[test]
    fn manager_embeds_its_icons() {
        assert!(
            WEB_HTML.contains(r#"<script type="application/json" id="icons">{"add":"\u003csvg"#)
        );
        assert!(!WEB_HTML.contains("<!-- icons -->"));
    }
}
