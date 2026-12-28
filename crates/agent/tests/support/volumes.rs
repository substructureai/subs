use axum::Router;
use axum::extract::Path;
use axum::http::StatusCode;
use axum::routing::get;
use flate2::Compression;
use flate2::write::GzEncoder;

use super::listen;

/// A tarball of a shop whose README says `about`.
pub fn shop(about: &str) -> Vec<u8> {
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let readme = format!("# {about}\n");
    for (path, text) in [
        ("shop-1/README.md", &*readme),
        ("shop-1/src/cart.rs", "fn total() {}\nfn tax() {}\n"),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        tar.append_data(&mut header, path, text.as_bytes()).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

/// The URL of a server with the shop at two branches.
pub async fn shops() -> String {
    let tarball = async |Path(at): Path<String>| match &*at {
        "main" => Ok(shop("Shop")),
        "feat/new" => Ok(shop("New")),
        _ => Err(StatusCode::NOT_FOUND),
    };
    let app = Router::new().route("/shop/{at}", get(tarball));
    format!("{}/shop/{{ref}}", listen(app).await)
}
