use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};

/// A server a person signs in to, on the page of their login.
pub struct Server {
    pub title: String,
    pub connected: bool,
    pub link: String,
}

const STYLE: &str = "
:root { color-scheme: light dark; --line: light-dark(#ddd, #3a3a3a); --quiet: light-dark(#666, #aaa); }
body { font: 16px/1.5 system-ui, sans-serif; max-width: 26rem; margin: 15vh auto 2rem; padding: 0 1.25rem; }
h1 { font-size: 1.35rem; line-height: 1.3; margin: 0 0 .5rem; }
p { margin: 0 0 1.25rem; color: var(--quiet); overflow-wrap: anywhere; }
ul { list-style: none; margin: 0 0 1.25rem; padding: 0; border: 1px solid var(--line); border-radius: 10px; }
li { display: flex; justify-content: space-between; gap: 1rem; padding: .75rem 1rem; }
li + li { border-top: 1px solid var(--line); }
button { font: inherit; font-weight: 600; width: 100%; padding: .7rem; border: 0; border-radius: 10px;
  background: light-dark(#111, #f2f2f2); color: light-dark(#fff, #111); cursor: pointer; }
[role=alert] { color: light-dark(#b00020, #ff8a8a); }
";

/// A page that says how something went.
pub fn said(status: StatusCode, title: &str, why: &str) -> Response {
    let body = format!("<h1>{}</h1><p>{}</p>", escaped(title), escaped(why));
    page(status, title, &body)
}

/// The page where `person` signs in to `servers`, and lets `client`, which is
/// at `to`, use `toolset`. `failed` if a sign-in just did.
pub fn allow(
    client: &str,
    to: &str,
    toolset: &str,
    person: &str,
    servers: &[Server],
    failed: bool,
) -> Response {
    let [client, to, toolset, person] = [client, to, toolset, person].map(escaped);
    let mut body = format!(
        "<h1>Let {client} use {toolset}?</h1>\
         <p>You're logged in as {person}. This connects {to}.</p>"
    );
    if failed {
        body += "<p role=\"alert\">That sign-in didn't work. Try it again.</p>";
    }
    if !servers.is_empty() {
        let missing = servers.iter().any(|server| !server.connected);
        body += match missing {
            true => "<p>Connect your accounts first. Tools you don't connect are left out.</p>",
            false => "<p>Your accounts are connected.</p>",
        };
        body += "<ul>";
        for server in servers {
            let title = escaped(&server.title);
            let state = match server.connected {
                true => "Connected".into(),
                false => format!("<a href=\"{}\">Connect</a>", escaped(&server.link)),
            };
            body += &format!("<li><span>{title}</span><span>{state}</span></li>");
        }
        body += "</ul>";
    }
    body += "<form method=\"post\"><button>Allow</button></form>";
    page(StatusCode::OK, "Connect", &body)
}

/// A page that runs no script, is kept nowhere, and is framed by no one.
fn page(status: StatusCode, title: &str, body: &str) -> Response {
    let title = escaped(title);
    let html = format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width\">\
         <title>{title}</title><style>{STYLE}</style><main>{body}</main></html>"
    );
    let policy = "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; \
                  base-uri 'none'";
    let headers = [
        (header::CONTENT_SECURITY_POLICY, policy),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CACHE_CONTROL, "no-store"),
    ];
    (status, headers, Html(html)).into_response()
}

fn escaped(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped += "&amp;",
            '<' => escaped += "&lt;",
            '>' => escaped += "&gt;",
            '"' => escaped += "&quot;",
            '\'' => escaped += "&#39;",
            c => escaped.push(c),
        }
    }
    escaped
}
