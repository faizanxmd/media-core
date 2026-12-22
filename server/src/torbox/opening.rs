//! Opening a film of the account, and the names its bytes go by.

use crate::playing::films::{Bytes, Stored};
use crate::torbox::account::NoLink;
use crate::torbox::TorBox;
use shared::bytes::{HttpOptions, Renew, Who};
use shared::container::Demuxer;
use shared::error::{Error, Result};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use streaming::CacheKey;

/// How much of a film is held in memory when it isn't kept on disk.
const IN_MEMORY: usize = 96 << 20;
/// How long a film waits while nothing at all comes from TorBox. Whoever watches is told long
/// before, and may leave; the film itself carries on when TorBox does.
const PATIENCE: Duration = Duration::from_secs(120);

/// What tells a film from every other, whatever its id in the account is today.
pub struct Identity {
    /// Of its torrent, in lower case.
    pub hash: String,
    pub size: u64,
}

impl TorBox {
    /// A file's identity and name, by the account's listing.
    pub fn file(&self, torrent: u64, file: u64) -> Option<(Identity, String)> {
        let all = self.account.torrents().ok()?;
        let t = all.into_iter().find(|t| t.id == torrent)?;
        let f = t.files.into_iter().find(|f| f.id == file)?;
        let hash = t.hash.trim().to_ascii_lowercase();
        let name = if f.short_name.is_empty() {
            t.name
        } else {
            f.short_name
        };
        Some((Identity { hash, size: f.size }, name))
    }

    pub fn open(&self, torrent: u64, file: u64, who: Who) -> Result<Bytes> {
        let identity = self.file(torrent, file).map(|(identity, _)| identity);
        self.open_known(torrent, file, identity, who)
    }

    /// Opens a file for reading. One whose identity is known is kept in the Film Store and
    /// shared by everyone who reads it, so each byte comes once. Any other, or without a
    /// Film Store, this reader has to itself, in memory.
    pub fn open_known(
        &self,
        torrent: u64,
        file: u64,
        identity: Option<Identity>,
        who: Who,
    ) -> Result<Bytes> {
        let link = self.account.link(torrent, file);
        let link =
            link.map_err(|(NoLink::OutOfReach(why) | NoLink::Refused(why))| Error::Refused(why))?;
        let account = self.account.clone();
        let renew = Renew(Arc::new(move || {
            account.new_link(torrent, file).map_err(|no| match no {
                NoLink::OutOfReach(why) => Error::Http(why),
                NoLink::Refused(why) => Error::Refused(why),
            })
        }));
        let how = HttpOptions {
            cache: IN_MEMORY,
            read_timeout: PATIENCE,
            renew: Some(renew),
            ..HttpOptions::default()
        };
        let known = identity.filter(|i| !i.hash.is_empty() && i.size > 0);
        let (Some(store), Some(i)) = (&self.store, known) else {
            let src = streaming::open(&link, how)?;
            src.reads_as(who);
            return Ok(Bytes { src, stored: None });
        };
        let key = stored_as(&i.hash, file);
        let film = store.open(CacheKey::new(key.clone(), i.size), &link, how)?;
        Ok(Bytes {
            src: film.reader(who),
            stored: Some(Stored { file: film, key }),
        })
    }
}

fn stored_as(hash: &str, file: impl std::fmt::Display) -> String {
    format!("tb_{hash}_{file}")
}

/// What a film's bytes are stored under, from the library's name for the file
/// (`torbox:<hash>:<file>:<size>`).
pub fn cache_key(identity_key: &str) -> Option<CacheKey> {
    let mut parts = identity_key.strip_prefix("torbox:")?.split(':');
    let (hash, file, size) = (parts.next()?, parts.next()?, parts.next()?);
    let size = size.parse().ok().filter(|&s| s > 0)?;
    Some(CacheKey::new(stored_as(hash, file), size))
}

/// The id a film goes by before the library knows it.
pub fn stream_key(torrent: u64, file: u64) -> String {
    format!("torbox/{torrent}/{file}")
}

/// The torrent and file in `torbox/<torrent>/<file>`, or in `tb_<torrent>_<file>` as older
/// apps write it.
pub fn parse_stream_path(path: &str) -> Option<(u64, u64)> {
    let path = path.trim_start_matches('/');
    let (torrent, file) = match path.strip_prefix("torbox/") {
        Some(rest) => rest.split_once('/')?,
        None => path.strip_prefix("tb_")?.split_once('_')?,
    };
    Some((torrent.parse().ok()?, file.parse().ok()?))
}

/// What a film's header says of its picture, sound and subtitles.
pub fn media_of(film: &dyn Demuxer, name: &str, size: u64) -> shared::json::Value {
    use crate::library::media_info::from_media_info;
    let mut media = from_media_info(film.info(), Path::new(name), size as i64);
    media.remove("chapters");
    media
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_paths() {
        assert_eq!(parse_stream_path("torbox/42/7"), Some((42, 7)));
        assert_eq!(parse_stream_path("/torbox/42/7"), Some((42, 7)));
        assert_eq!(parse_stream_path("tb_42_7"), Some((42, 7)));
        assert_eq!(parse_stream_path("torbox/42"), None);
        assert_eq!(parse_stream_path("torbox/42/7/extra"), None);
        assert_eq!(parse_stream_path("Movies/a.mkv"), None);
    }
}
