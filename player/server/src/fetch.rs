//! One pooled transport for metadata, cloud APIs and ranged probes.
use reqwest::blocking::{multipart, Client, RequestBuilder, Response};
use std::{
    io::{self, Read},
    sync::LazyLock,
    time::Duration,
};

static CLIENT: LazyLock<Client> = LazyLock::new(|| {
    Client::builder()
        // GitHub and others refuse requests that don't say who is asking.
        .user_agent(concat!("media-core/", env!("CARGO_PKG_VERSION")))
        // A signed link must not be handed to the next host it redirects to.
        .referer(false)
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::limited(8))
        .build()
        .expect("initialize HTTP transport")
});

pub(crate) fn has_control_char(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7F)
}

pub(crate) fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub(crate) fn request(
    method: reqwest::Method,
    url: &str,
    bearer: Option<&str>,
) -> io::Result<RequestBuilder> {
    if has_control_char(url) || bearer.is_some_and(has_control_char) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "control character in URL or header",
        ));
    }
    let mut req = CLIENT.request(method, url);
    if let Some(key) = bearer {
        req = req.bearer_auth(key);
    }
    Ok(req)
}

pub(crate) fn send(req: RequestBuilder) -> io::Result<Response> {
    req.send().map_err(|e| {
        // Outer message alone is only "error sending request": add why (DNS, refused, TLS).
        let e = e.without_url();
        let mut why = e.to_string();
        let mut source = std::error::Error::source(&e);
        while let Some(s) = source {
            why.push_str(&format!(": {s}"));
            source = s.source();
        }
        io::Error::other(why)
    })
}

pub(crate) fn bytes(response: Response, max: u64) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    response.take(max + 1).read_to_end(&mut body)?;
    if body.len() as u64 > max {
        return Err(io::Error::other("response too large"));
    }
    Ok(body)
}

pub(crate) fn fetch_bytes(url: &str, bearer: Option<&str>) -> io::Result<Vec<u8>> {
    let response = send(request(reqwest::Method::GET, url, bearer)?)?;
    if !response.status().is_success() {
        return Err(io::Error::other(format!("HTTP {}", response.status())));
    }
    bytes(response, 16 << 20)
}

pub(crate) enum Body<'a> {
    Get,
    Json(&'a str),
    Form(&'a [(String, String)]),
}

// TorBox returns structured errors even for non-success statuses.
pub(crate) fn api(
    url: &str,
    bearer: Option<&str>,
    body: Body<'_>,
    seconds: u64,
) -> Result<Vec<u8>, String> {
    let method = match body {
        Body::Get => reqwest::Method::GET,
        _ => reqwest::Method::POST,
    };
    let req = request(method, url, bearer)
        .map_err(|e| e.to_string())?
        .timeout(Duration::from_secs(seconds));
    let req = match body {
        Body::Get => req,
        Body::Json(data) => req
            .header("Content-Type", "application/json")
            .body(data.to_owned()),
        Body::Form(fields) => {
            let mut form = multipart::Form::new();
            for (k, v) in fields {
                if has_control_char(k) || has_control_char(v) {
                    return Err("control character in form field".into());
                }
                form = form.text(k.clone(), v.clone());
            }
            req.multipart(form)
        }
    };
    send(req)
        .and_then(|r| bytes(r, 16 << 20))
        .map_err(|e| e.to_string())
}

// Local RPC secrets must never follow redirects or traverse a system proxy.
pub(crate) fn local() -> &'static Client {
    static LOCAL: LazyLock<Client> = LazyLock::new(|| {
        Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(5))
            .build()
            .expect("initialize RPC transport")
    });
    &LOCAL
}
