//! Where a film is on the network, what goes with every request there, and following it.

use crate::http::{Kept, Reply, Request, Url};
use shared::bytes::{HttpOptions, Renew};
use shared::error::{Error, Result};

/// Where a film is now, and what may be sent there.
#[derive(Clone)]
pub(crate) struct Link {
    /// The link first given: credentials only go to its server.
    asked: Url,
    /// Where it leads (a redirect or a renewed link replaces it).
    pub url: Url,
    headers: Vec<(String, String)>,
    pub renew: Option<Renew>,
    /// There is no link yet: `url` leads nowhere, and a new link has to be asked for first.
    pub missing: bool,
}

impl Link {
    pub fn new(url: Url, http: &HttpOptions) -> Link {
        Link {
            asked: url.clone(),
            url,
            headers: http.headers.clone(),
            renew: http.renew.clone(),
            missing: false,
        }
    }

    /// Stands in for a link nobody could be asked for yet.
    pub fn missing(http: &HttpOptions) -> Result<Link> {
        let nowhere = Url::parse("http://no-link.invalid/")?;
        Ok(Link {
            missing: true,
            ..Link::new(nowhere, http)
        })
    }

    /// A fresh link to the same film, and how big the file there is.
    pub fn renewed(&self, http: &HttpOptions) -> Result<(Link, u64)> {
        let renew = self.renew.as_ref().ok_or(Error::Cancelled)?;
        let url = Url::parse(&(renew.0)()?)?;
        let link = Link {
            asked: url.clone(),
            url,
            missing: false,
            ..self.clone()
        };
        link.look(http)
    }

    /// What goes with a request to `url`, without credentials for another server than the one
    /// they were given for.
    pub fn headers_for(&self, url: &Url) -> Vec<(String, String)> {
        let private =
            |k: &str| k.eq_ignore_ascii_case("authorization") || k.eq_ignore_ascii_case("cookie");
        let same = url.same_server(&self.asked);
        let sent = self.headers.iter().filter(|(k, _)| same || !private(k));
        sent.cloned().collect()
    }

    /// Follows the link to where it leads and asks how big the file there is.
    pub fn look(mut self, http: &HttpOptions) -> Result<(Link, u64)> {
        for _ in 0..=5 {
            let mut watched = None;
            let halt = http.halt.as_deref();
            let reply = Request {
                url: &self.url,
                headers: &self.headers_for(&self.url),
                from: 0,
                to: Some(0),
                connect_timeout: http.connect_timeout,
                read_timeout: http.read_timeout,
            }
            .exchange(Kept::claim(&self.url), |sock| {
                if let (Some(h), Some(id)) = (halt, watched.take()) {
                    h.unwatch_opening(id);
                }
                watched = halt.map(|h| h.watch_opening(sock));
            });
            if let (Some(h), Some(id)) = (halt, watched) {
                h.unwatch_opening(id);
                if h.is_set() {
                    return Err(Error::Cancelled);
                }
            }
            match reply? {
                Reply::Body(mut r) => {
                    if !r.ranges {
                        // It could only ever play from the start, with no seeking.
                        return Err(Error::unsupported("the server can't send part of a file"));
                    }
                    let len = r
                        .total
                        .ok_or_else(|| Error::Http("server did not say the file size".into()))?;
                    let _ = r.read_into(&mut [0]);
                    return Ok((self, len));
                }
                Reply::Moved(to) => self.url = self.url.join(&to)?,
            }
        }
        Err(Error::Http("too many redirects".into()))
    }
}
