//! The dashboard SPA (`web/`), embedded at build time: `index.html` and
//! `style.css` as written, `app.js` as built by `bun run build` (checked
//! in as `web/dist/app.js`, so the Nix build needs no JavaScript tooling).
//!
//! tend: Jacquard / Daemons / Controller

const INDEX: &[u8] = include_bytes!("../../../web/index.html");
const STYLE: &[u8] = include_bytes!("../../../web/style.css");
const APP: &[u8] = include_bytes!("../../../web/dist/app.js");

/// The asset at `path` and its content type.
pub(crate) fn asset(path: &str) -> Option<(&'static [u8], &'static str)> {
    match path {
        "/" | "/index.html" => Some((INDEX, "text/html; charset=utf-8")),
        "/style.css" => Some((STYLE, "text/css; charset=utf-8")),
        "/app.js" => Some((APP, "text/javascript; charset=utf-8")),
        _ => None,
    }
}
