//! The people who watch.

use crate::doors::ask::{done, list, say_value, Answer, Ask};
use crate::library::profiles::Profile;

pub fn all(ask: &Ask) -> Answer {
    list("profiles", &ask.app.profiles.list(), Profile::to_json)
}

pub fn add(ask: &Ask) -> Answer {
    let b = ask.json()?;
    say_value(&ask.app.profiles.create(b.s("name"))?.to_json())
}

pub fn rename(ask: &Ask) -> Answer {
    let b = ask.json()?;
    let renamed = ask.app.profiles.rename(ask.parts[0], b.s("name"))?;
    say_value(&renamed.to_json())
}

pub fn delete(ask: &Ask) -> Answer {
    ask.app.profiles.delete(ask.parts[0])?;
    done()
}
