use std::net::{Ipv4Addr, SocketAddr};

use axum::Router;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use substructure_files::{Entry, Kind};
use substructure_workspaces::{Artifact, Caller, Error, Page, Workspaces};
use tokio::net::TcpListener;

/// The port pages are at on this computer.
pub const PORT: u16 = 4180;

/// Pages for the person at this computer, each at a host name of its own,
/// so that one can't read another's data. It listens here only, so it
/// shows them their private ones.
#[derive(Clone)]
struct Pages {
    all: Workspaces,
    person: Caller,
}

/// Where a browser on this computer opens `artifact`.
pub fn url(artifact: &Artifact, port: u16) -> String {
    format!("http://{}.localhost:{port}/", artifact.address)
}

pub async fn serve(all: Workspaces, person: Caller, port: u16) -> anyhow::Result<()> {
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await?;
    axum::serve(listener, router(all, person)).await?;
    Ok(())
}

pub fn router(all: Workspaces, person: Caller) -> Router {
    let pages = Pages { all, person };
    Router::new().fallback(get(page)).with_state(pages)
}

async fn page(
    State(pages): State<Pages>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let missing = || (StatusCode::NOT_FOUND, "There is no page here.").into_response();
    let host = headers.get(header::HOST);
    let host = host.and_then(|host| host.to_str().ok());
    let host = host.map(|host| host.split_once(':').map_or(host, |(name, _)| name));
    let Some(address) = host.and_then(|host| host.strip_suffix(".localhost")) else {
        return missing();
    };
    let Some(path) = decoded(uri.path()) else {
        return missing();
    };
    let found = pages.all.page(Some(&pages.person), address, &path).await;
    // A page's links are relative to its folder, whose path ends in `/`.
    let folder = matches!(
        found,
        Ok(Page::Folder(_)
            | Page::File {
                of_folder: true,
                ..
            })
    );
    if folder && !path.ends_with('/') {
        return Redirect::temporary(&format!("{}/", uri.path())).into_response();
    }
    match found {
        Ok(Page::File { entry, bytes, .. }) => file(&entry, bytes, &headers),
        Ok(Page::Folder(entries)) => ([GUARD, FRESH], Html(listing(&entries))).into_response(),
        Err(Error::NotFound(_) | Error::Files(_)) => missing(),
        Err(error) => {
            eprintln!("{address}{path}: {error}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "This page could not be read.",
            )
                .into_response()
        }
    }
}

/// No site shows a page as part of its own.
const GUARD: (HeaderName, HeaderValue) = (
    header::CONTENT_SECURITY_POLICY,
    HeaderValue::from_static("frame-ancestors 'self'"),
);

/// A browser asks each time whether it has the latest.
const FRESH: (HeaderName, HeaderValue) =
    (header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));

fn file(entry: &Entry, bytes: Vec<u8>, asked: &HeaderMap) -> Response {
    let tag = format!("\"{}\"", entry.hash);
    let held = asked.get(header::IF_NONE_MATCH);
    if held.is_some_and(|held| held.as_bytes() == tag.as_bytes()) {
        return (StatusCode::NOT_MODIFIED, [GUARD, FRESH]).into_response();
    }
    let headers = [
        (header::CONTENT_TYPE, kind(entry)),
        (header::ETAG, tag),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        (header::REFERRER_POLICY, "no-referrer".to_owned()),
    ];
    ([GUARD, FRESH], headers, bytes).into_response()
}

/// The type a browser is told `entry` is.
fn kind(entry: &Entry) -> String {
    let mime = match &entry.mime {
        Some(mime) => mime.clone(),
        None => match mime_guess::from_path(&entry.name).first() {
            Some(mime) => mime.to_string(),
            None if entry.is_text() => "text/plain".to_owned(),
            None => "application/octet-stream".to_owned(),
        },
    };
    match entry.is_text() && !mime.contains("charset") {
        true => format!("{mime}; charset=utf-8"),
        false => mime,
    }
}

/// A page of links to `entries`.
fn listing(entries: &[Entry]) -> String {
    let links = entries.iter().map(|entry| {
        let slash = match entry.kind {
            Kind::Dir => "/",
            Kind::File => "",
        };
        let to = utf8_percent_encode(&entry.name, NON_ALPHANUMERIC);
        let name = entry.name.replace('&', "&amp;").replace('<', "&lt;");
        format!("<li><a href=\"./{to}{slash}\">{name}{slash}</a></li>")
    });
    let links: String = links.collect();
    format!("<!doctype html><meta charset=\"utf-8\"><title>Files</title><ul>{links}</ul>")
}

fn decoded(path: &str) -> Option<String> {
    let path = percent_decode_str(path).decode_utf8().ok()?;
    Some(path.into_owned())
}
