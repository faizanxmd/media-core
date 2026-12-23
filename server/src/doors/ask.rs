//! What someone at a door asks for, and the ways to answer.

use crate::app::App;
use crate::doors::auth::Who;
use crate::doors::http::{Request, Response};
use crate::refused::{Refused, Why};
use crate::{library, Handle};
use shared::json::{self, Value};
use std::net::SocketAddr;

/// One request that the entrance let in.
pub struct Ask<'a> {
    pub core: &'a Handle,
    pub app: &'a App,
    pub req: &'a Request,
    /// The address of this server that it came to.
    pub local: SocketAddr,
    /// `None` at the doors open to anyone, where nobody was asked for a key.
    pub who: Option<Who>,
    /// What stands in the `{…}` places of the door's address, in order.
    pub parts: Vec<&'a str>,
}

/// What a door gives back. A refusal is told as `{"error":…,"ok":false}`.
pub type Answer = Result<Response, Refusal>;

#[derive(Debug)]
pub struct Refusal {
    pub status: u16,
    pub why: String,
}

impl<S: Into<String>> From<(u16, S)> for Refusal {
    fn from((status, why): (u16, S)) -> Refusal {
        let why = why.into();
        Refusal { status, why }
    }
}

impl From<library::Error> for Refusal {
    fn from(e: library::Error) -> Refusal {
        let status = match e {
            library::Error::NotFound(_) => 404,
            library::Error::Invalid(_) => 400,
            _ => 500,
        };
        (status, e.to_string()).into()
    }
}

impl From<Refused> for Refusal {
    fn from(no: Refused) -> Refusal {
        let status = match no.why {
            Why::Senseless => 400,
            Why::Protected => 403,
            Why::Missing => 404,
            Why::NotNow => 409,
            Why::Broken => 500,
            Why::OutOfReach => 502,
            Why::Unavailable => 503,
        };
        (status, no.words).into()
    }
}

impl From<Refusal> for Response {
    fn from(r: Refusal) -> Response {
        let told = vec![("ok", false.into()), ("error", r.why.into())];
        json(r.status, &map(told))
    }
}

impl Ask<'_> {
    pub fn query(&self, k: &str) -> Option<&str> {
        self.req.query(k)
    }

    /// The JSON sent along.
    pub fn json(&self) -> Result<Value, Refusal> {
        let text = std::str::from_utf8(&self.req.body).map_err(|_| (400, "invalid utf-8 body"))?;
        Ok(json::parse(text).map_err(|_| (400, "invalid json"))?)
    }

    /// The JSON object sent along, saying what is wrong with it if it isn't one.
    pub fn object(&self) -> Result<Value, Refusal> {
        let text = std::str::from_utf8(&self.req.body).map_err(|_| (400, "bad JSON: not UTF-8"))?;
        match json::parse(text) {
            Ok(v @ Value::Obj(_)) => Ok(v),
            Ok(_) => refuse(400, "bad JSON: expected an object"),
            Err(e) => refuse(400, format!("bad JSON: {e}")),
        }
    }

    /// The viewer named in the request, if any.
    pub fn viewer(&self) -> Option<&str> {
        let given = |s: &&str| !s.trim().is_empty();
        self.req
            .header("x-media-core-profile")
            .filter(given)
            .or_else(|| self.query("profile").filter(given))
    }

    /// Whose watching this is about: `None` when that profile is gone.
    pub fn profile(&self) -> Option<String> {
        self.app.profile_id(self.viewer())
    }

    pub fn device(&self) -> Option<String> {
        match &self.who {
            Some(Who::Device(d)) => Some(d.id.clone()),
            _ => None,
        }
    }

    /// From a viewer's app, not the web manager: a device key, with no manager session
    /// cookie and none of the headers a browser adds to its own fetches.
    /// Refuses while the library can't be written to.
    pub fn library_can_change(&self) -> Result<(), Refusal> {
        if self.app.storage_failed() {
            return refuse(503, "Library storage unavailable. Retry later.");
        }
        Ok(())
    }
}

pub fn refuse<T>(status: u16, why: impl Into<String>) -> Result<T, Refusal> {
    Err((status, why).into())
}

/// A JSON object of these, sorted by name.
pub fn map(mut pairs: Vec<(&str, Value)>) -> Value {
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    Value::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

pub fn json(status: u16, v: &Value) -> Response {
    let mut body = v.to_json().into_bytes();
    body.push(b'\n');
    Response::new(status, "application/json", body).header("Cache-Control", "no-store")
}

pub fn say(pairs: Vec<(&str, Value)>) -> Answer {
    say_value(&map(pairs))
}

pub fn say_value(v: &Value) -> Answer {
    Ok(json(200, v))
}

pub fn done() -> Answer {
    done_with(vec![])
}

/// Done, and what came of it.
pub fn done_with(mut pairs: Vec<(&str, Value)>) -> Answer {
    pairs.push(("ok", true.into()));
    say(pairs)
}

/// `{name: [each of them]}`.
pub fn list<T>(name: &str, all: &[T], one: impl Fn(&T) -> Value) -> Answer {
    say(vec![(name, Value::Arr(all.iter().map(one).collect()))])
}

pub fn not_found() -> Answer {
    Ok(Response::text(404, "404 page not found"))
}
