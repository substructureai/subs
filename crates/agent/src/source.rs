use std::collections::HashMap;
use std::io::Read;
use std::path::Component;
use std::sync::Arc;
use std::time::Duration;

use flate2::read::GzDecoder;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::header::{ETAG, IF_NONE_MATCH, LOCATION};
use reqwest::redirect::Policy;
use reqwest::{Client, Response, StatusCode};
use substructure_volumes::{Caller, Error, Metadata, Volumes};
use tokio::sync::Mutex;
use tokio::time::{Instant, timeout};
use url::Url;

use crate::error::say;
use crate::{Headers, Volume};

const EVERY: Duration = Duration::from_secs(60);

/// The longest one download takes.
const TIMEOUT: Duration = Duration::from_secs(120);

/// The most bytes of a tarball, of its files, and of one file. A larger
/// file is left out.
const MAX_TARBALL: usize = 128 << 20;
const MAX_FILES: u64 = 512 << 20;
const MAX_FILE: u64 = 8 << 20;

/// The most redirects one download follows.
const REDIRECTS: usize = 5;

/// What stands for the ref in a volume's URL.
pub const REF: &str = "{ref}";

/// The metadata that says what URL a snapshot is a copy of.
const URL: &str = "subs.url";

/// Copies what volumes have at their URLs: each ref a branch, brought up
/// to date as it is used.
#[derive(Clone)]
pub struct Sources {
    http: Client,
    /// How long after a ref was last looked at it is looked at again.
    every: Duration,
    looked: Arc<Mutex<HashMap<Key, Arc<Mutex<Looked>>>>>,
}

/// A volume's id, its URL and the ref.
type Key = (String, String, String);

/// When a ref was last looked at, the tag it had, and why it could not be
/// read.
#[derive(Default)]
struct Looked {
    at: Option<Instant>,
    tag: Option<String>,
    failed: Option<String>,
}

/// What a URL answered with.
enum Found {
    Same,
    Tarball(Vec<u8>, Option<String>),
}

impl Sources {
    pub fn new() -> Result<Self, reqwest::Error> {
        let http = Client::builder()
            .redirect(Policy::none())
            .user_agent("subs")
            .build()?;
        Ok(Self {
            http,
            every: EVERY,
            looked: Arc::default(),
        })
    }

    /// Makes sure that `volume` of `all`, `owner`'s, has `at`: one of its
    /// snapshots, or else a branch with what `settings` has at that ref,
    /// looked at again at most once a minute. If that can't be read, the
    /// branch stays as it was, or refused if there was none.
    pub async fn update(
        &self,
        all: &Volumes,
        owner: &Caller,
        volume: &str,
        settings: &Volume,
        at: &str,
    ) -> Result<(), String> {
        let had = match all.snapshot(owner, volume, at).await {
            Ok(snapshot) if snapshot.id == at => return Ok(()),
            Ok(snapshot) => snapshot.metadata.get(URL) == Some(&settings.url),
            Err(Error::NoRef(_)) => false,
            Err(error) => return Err(say(error)),
        };
        let key = (volume.to_owned(), settings.url.clone(), at.to_owned());
        let looked = self.looked.lock().await.entry(key).or_default().clone();
        let mut looked = looked.lock().await;
        if looked.at.is_none_or(|at| at.elapsed() >= self.every) {
            let tag = looked.tag.clone().filter(|_| had);
            let read = self.read(all, owner, volume, settings, at, tag).await;
            looked.at = Some(Instant::now());
            match read {
                Ok(tag) => (looked.tag, looked.failed) = (tag, None),
                Err(error) => {
                    tracing::warn!(error, volume, at, "could not read a volume's URL");
                    looked.failed = Some(error);
                }
            }
        }
        match &looked.failed {
            Some(failed) if !had => Err(failed.clone()),
            _ => Ok(()),
        }
    }

    /// Moves branch `at` to what is there, unless that has `tag`. The tag
    /// it has.
    async fn read(
        &self,
        all: &Volumes,
        owner: &Caller,
        volume: &str,
        settings: &Volume,
        at: &str,
        tag: Option<String>,
    ) -> Result<Option<String>, String> {
        // Encoded or not, a URL reads `..` as the path above.
        if at.is_empty() || at == "." || at.contains("..") {
            return Err("it is not a branch, tag or commit".into());
        }
        let encoded = utf8_percent_encode(at, NON_ALPHANUMERIC).to_string();
        let url = Url::parse(&settings.url.replace(REF, &encoded)).map_err(say)?;
        let got = self.get(url, &settings.headers, tag.as_deref());
        let got = timeout(TIMEOUT, got).await.map_err(say)??;
        let Found::Tarball(bytes, tag) = got else {
            return Ok(tag);
        };
        let files = tokio::task::spawn_blocking(move || unpack(&bytes));
        let (folder, files) = files.await.map_err(say)??;
        let (what, from) = (
            format!("copy {}", folder.as_deref().unwrap_or(at)),
            Metadata::from([(URL, &*settings.url)]),
        );
        let made = all.import(owner, volume, at, files, &what, from).await;
        made.map_err(say)?;
        Ok(tag)
    }

    /// What `url` has, unless that has `tag`. `headers` go only to its own
    /// host, and a redirect is followed only to one as safe.
    async fn get(&self, url: Url, headers: &Headers, tag: Option<&str>) -> Result<Found, String> {
        let mut next = url.clone();
        for _ in 0..=REDIRECTS {
            let mut request = self.http.get(next.clone());
            if next.origin() == url.origin() {
                for (name, value) in &headers.0 {
                    request = request.header(name, value);
                }
            }
            if let Some(tag) = tag {
                request = request.header(IF_NONE_MATCH, tag);
            }
            let answer = request.send().await;
            let mut answer = answer.map_err(|error| say(error.without_url()))?;
            let status = answer.status();
            if status == StatusCode::NOT_MODIFIED {
                return Ok(Found::Same);
            }
            if status.is_success() {
                let tag = header(&answer, ETAG.as_str());
                return Ok(Found::Tarball(body(&mut answer).await?, tag));
            }
            let to = header(&answer, LOCATION.as_str()).filter(|_| status.is_redirection());
            let Some(to) = to else {
                return Err(match status {
                    StatusCode::NOT_FOUND => "it does not exist".into(),
                    status => format!("its URL answered {status}"),
                });
            };
            let to = next.join(&to).map_err(say)?;
            if to.scheme() != "https" && to.scheme() != url.scheme() {
                return Err("its URL sends to one that is not https".into());
            }
            next = to;
        }
        Err("its URL sends to too many others".into())
    }
}

fn header(answer: &Response, name: &str) -> Option<String> {
    let value = answer.headers().get(name)?.to_str().ok()?;
    Some(value.to_owned())
}

async fn body(answer: &mut Response) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    while let Some(chunk) = answer
        .chunk()
        .await
        .map_err(|error| say(error.without_url()))?
    {
        if bytes.len() + chunk.len() > MAX_TARBALL {
            return Err(format!("its tarball is over {MAX_TARBALL} bytes"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

type Unpacked = (Option<String>, Vec<(String, Vec<u8>)>);

/// The one folder of a gzipped tarball, whose name often has the commit, and
/// its files by their paths there. Links, files over [`MAX_FILE`] and paths
/// out of it are left out.
fn unpack(tarball: &[u8]) -> Result<Unpacked, String> {
    let bad = |error: std::io::Error| format!("it is not a gzipped tarball: {error}");
    // Bounds what is unpacked, whatever the headers say.
    let unzipped = GzDecoder::new(tarball).take(MAX_FILES);
    let mut archive = tar::Archive::new(unzipped);
    let mut folder = None;
    let mut files = Vec::new();
    for entry in archive.entries().map_err(bad)? {
        let mut entry = entry.map_err(bad)?;
        let path = entry.path().map_err(bad)?.into_owned();
        let names: Option<Vec<&str>> = path
            .components()
            .filter(|part| !matches!(part, Component::CurDir))
            .map(|part| match part {
                Component::Normal(name) => name.to_str(),
                _ => None,
            })
            .collect();
        let inside = names.as_deref().and_then(|names| names.get(1..));
        let Some(inside) = inside.filter(|names| !names.is_empty()) else {
            continue;
        };
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let inside = inside.join("/");
        folder = folder.or_else(|| names.as_ref()?.first().map(|name| (*name).to_owned()));
        if entry.size() > MAX_FILE {
            tracing::info!(path = inside, size = entry.size(), "left out a large file");
            continue;
        }
        let mut bytes = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut bytes).map_err(bad)?;
        files.push((inside, bytes));
    }
    match archive.into_inner().limit() {
        0 => Err(format!("its files are over {MAX_FILES} bytes")),
        _ => Ok((folder, files)),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex as Shared;

    use axum::Router;
    use axum::extract::Request;
    use axum::http::HeaderMap;
    use axum::response::{IntoResponse, Response as Answer};
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use substructure_volumes::MAIN;
    use tempfile::tempdir;

    use super::*;

    /// What a server has at each path, and the requests it was sent.
    #[derive(Clone, Default)]
    struct Server {
        has: Arc<Shared<HashMap<String, Answers>>>,
        sent: Arc<Shared<Vec<(String, HeaderMap)>>>,
    }

    #[derive(Clone)]
    enum Answers {
        Tarball(Vec<u8>),
        To(String),
        Down,
    }

    impl Server {
        async fn start(&self) -> String {
            let server = self.clone();
            let app = Router::new().fallback(move |request: Request| {
                let server = server.clone();
                async move { server.answer(request) }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await });
            url
        }

        fn answer(&self, request: Request) -> Answer {
            let path = request.uri().path().to_owned();
            let headers = request.headers().clone();
            let sent = (path.clone(), headers.clone());
            self.sent.lock().unwrap().push(sent);
            match self.has.lock().unwrap().get(&path).cloned() {
                Some(Answers::Tarball(bytes)) => {
                    let tag = format!("\"{}\"", substructure_files::hash(&bytes));
                    if headers.get(IF_NONE_MATCH).is_some_and(|had| *had == *tag) {
                        return StatusCode::NOT_MODIFIED.into_response();
                    }
                    ([(ETAG, tag)], bytes).into_response()
                }
                Some(Answers::To(url)) => (StatusCode::FOUND, [(LOCATION, url)]).into_response(),
                Some(Answers::Down) => StatusCode::BAD_GATEWAY.into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }

        fn put(&self, path: &str, answers: Answers) {
            self.has.lock().unwrap().insert(path.into(), answers);
        }

        fn sent(&self) -> Vec<(String, HeaderMap)> {
            std::mem::take(&mut *self.sent.lock().unwrap())
        }
    }

    /// A tarball of `files` in one folder, with a link and a path out of it.
    fn tarball(files: &[(&str, &str)]) -> Answers {
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for (path, text) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(text.len() as u64);
            header.set_mode(0o644);
            let path = format!("shop-4f0b/{path}");
            tar.append_data(&mut header, path, text.as_bytes()).unwrap();
        }
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(tar::EntryType::Symlink);
        link.set_size(0);
        tar.append_link(&mut link, "shop-4f0b/link", "/etc/passwd")
            .unwrap();
        let mut out = tar::Header::new_gnu();
        out.set_size(1);
        let name = b"shop-4f0b/../../out";
        out.as_mut_bytes()[..name.len()].copy_from_slice(name);
        out.set_cksum();
        tar.append(&out, &b"x"[..]).unwrap();
        Answers::Tarball(tar.into_inner().unwrap().finish().unwrap())
    }

    /// A volume of `all`, and what updates it from `url`, looking each time.
    struct Test {
        all: Volumes,
        owner: Caller,
        volume: String,
        settings: Volume,
        sources: Sources,
    }

    impl Test {
        async fn new(dir: &std::path::Path, url: &str) -> Self {
            let all = Volumes::open(dir.join("files.db"), 1 << 20).unwrap();
            let owner = Caller::Person(all.person("tenant").await.unwrap());
            let volume = all.create(&owner, "shop", None, Metadata::default()).await;
            let mut settings = Volume::new(url);
            let token = ("authorization".to_owned(), "Bearer secret".to_owned());
            settings.headers = Headers(BTreeMap::from([token]));
            Self {
                volume: volume.unwrap().id,
                all,
                owner,
                settings,
                sources: Sources {
                    every: Duration::ZERO,
                    ..Sources::new().unwrap()
                },
            }
        }

        /// The files at `at`, brought up to date.
        async fn at(&self, at: &str) -> Result<Vec<String>, String> {
            let Self {
                all, owner, volume, ..
            } = self;
            let updated = self.sources.update(all, owner, volume, &self.settings, at);
            updated.await?;
            let files = all.files_in(owner, volume, at, "", Some("**")).await;
            let files = files.unwrap().into_iter();
            Ok(files.map(|(path, _)| path).collect())
        }
    }

    #[tokio::test]
    async fn a_ref_is_copied_as_it_changes_and_its_last_copy_is_kept() {
        let server = Server::default();
        let url = format!("{}/repo/{{ref}}", server.start().await);
        let dir = tempdir().unwrap();
        let mut test = Test::new(dir.path(), &url).await;
        assert_eq!(test.at(MAIN).await.unwrap_err(), "it does not exist");
        server.put(
            "/repo/main",
            tarball(&[("a.md", "one"), ("src/b.rs", "two")]),
        );
        assert_eq!(test.at(MAIN).await.unwrap(), ["a.md", "src/b.rs"]);
        let first = test.all.snapshot(&test.owner, &test.volume, MAIN).await;
        let first = first.unwrap().id;

        assert_eq!(test.at(MAIN).await.unwrap().len(), 2);
        let last = server.sent().pop().unwrap().1;
        assert!(last.contains_key(IF_NONE_MATCH), "it asks if it changed");
        server.put("/repo/main", tarball(&[("c.md", "three")]));
        assert_eq!(test.at(MAIN).await.unwrap(), ["c.md"]);
        server.sent();
        assert_eq!(test.at(&first).await.unwrap(), ["a.md", "src/b.rs"]);
        assert!(server.sent().is_empty(), "a snapshot never changes");

        server.put("/repo/main", Answers::Down);
        assert_eq!(test.at(MAIN).await.unwrap(), ["c.md"]);
        server.put("/repo/feat%2Fx", tarball(&[("x", "")]));
        assert_eq!(test.at("feat/x").await.unwrap(), ["x"]);
        assert!(test.at("../other").await.is_err());
        let nope = test.at("nope").await.unwrap_err();
        assert_eq!(nope, "it does not exist");

        server.sent();
        test.sources.every = EVERY;
        assert_eq!(test.at(MAIN).await.unwrap(), ["c.md"]);
        assert_eq!(test.at("nope").await.unwrap_err(), nope);
        assert!(server.sent().is_empty(), "it was looked at just now");
        test.settings.url = url.replace("repo", "other");
        assert!(test.at(MAIN).await.is_err(), "a copy of another URL");
    }

    #[tokio::test]
    async fn a_token_goes_to_no_other_host() {
        let (server, other) = (Server::default(), Server::default());
        let url = server.start().await;
        let to = other.start().await;
        let dir = tempdir().unwrap();
        let test = Test::new(dir.path(), &format!("{url}/{{ref}}")).await;
        server.put("/main", Answers::To("/moved".into()));
        server.put("/moved", Answers::To(format!("{to}/tar")));
        other.put("/tar", tarball(&[("a", "")]));

        assert_eq!(test.at(MAIN).await.unwrap(), ["a"]);

        let keyed = |server: &Server| {
            let sent = server.sent().into_iter();
            let keyed = sent.map(|(_, headers)| headers.contains_key("authorization"));
            keyed.collect::<Vec<_>>()
        };
        assert_eq!(keyed(&server), [true, true]);
        assert_eq!(keyed(&other), [false]);
        other.put("/tar", Answers::To(format!("{to}/tar")));
        server.put("/loop", Answers::To(format!("{to}/tar")));
        let looped = test.at("loop").await.unwrap_err();
        assert_eq!(looped, "its URL sends to too many others");
        server.put("/page", Answers::Tarball(b"<html>".to_vec()));
        let page = test.at("page").await.unwrap_err();
        assert!(page.starts_with("it is not a gzipped tarball"), "{page}");
    }
}
