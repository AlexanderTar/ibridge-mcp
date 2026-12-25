// SPDX-License-Identifier: Apache-2.0

//! The stylesheet, font and icons the pages use, served by the server itself.
//!
//! They are compiled in, so a self-hosted server needs no other site for its look, and the
//! pages make no outside request. The stylesheet is the design system in `site/design`
//! (tokens, then components) followed by `assets/server.css`, the few pieces the pages
//! need beyond it.

use std::sync::LazyLock;

use axum::Router;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

// The files in `assets/design/` are copies of `site/design/`, which a published crate cannot
// reach; a test in `pages/assets_tests.rs` fails when a copy drifts.
const STYLESHEET: &str = concat!(
    include_str!("../assets/design/tokens.css"),
    include_str!("../assets/design/components.css"),
    include_str!("../assets/server.css"),
);
/// Apple's logo, Apple's own artwork (see `assets/NOTICE`), committed unmodified. While both
/// files exist `build.rs` turns on `cfg(apple_logo)`: the server then serves them, and
/// the button shows the white logo on its black light-mode background and the black one on
/// its white dark-mode background. Each file draws its own button-coloured square, so the
/// button keeps one flat colour (no hover tint) for the square to blend into.
#[cfg(apple_logo)]
const APPLE_LOGO_WHITE: &str = include_str!("../assets/apple-logo-white.svg");
#[cfg(apple_logo)]
const APPLE_LOGO_BLACK: &str = include_str!("../assets/apple-logo-black.svg");
/// The logo files are 56 × 56 with the 44 × 44 button-coloured square inset by 6, so the image
/// is laid out at 44 × 44 and its transparent margin overhangs the button.
#[cfg(apple_logo)]
const APPLE_LOGO_CSS: &str = "
:root { --apple-logo: url(/static/apple-logo-white.svg); }
@media (prefers-color-scheme: dark) { :root:not([data-theme=\"light\"]) { --apple-logo: url(/static/apple-logo-black.svg); } }
:root[data-theme=\"dark\"] { --apple-logo: url(/static/apple-logo-black.svg); }
.btn-apple::before { content: \"\"; flex: none; width: 56px; height: 56px; margin: -6px -6px -6px -14px; background: var(--apple-logo) center / 56px 56px no-repeat; }
";
/// The typeface the stylesheet's `@font-face` names with a relative `url()`, so it is served
/// next to the stylesheet. Its licence (SIL OFL 1.1) is `assets/design/OFL-Outfit.txt`.
const FONT: &[u8] = include_bytes!("../assets/design/outfit.woff2");
const FAVICON: &str = include_str!("../assets/design/b-cloud-arch-favicon.svg");
/// The icon at the server root: a full-bleed square with solid colours. Claude's connector
/// list ignores the transparent, colour-scheme-aware `FAVICON`, so the root files are a tile.
const ROOT_FAVICON: &str = include_str!("../assets/favicon.svg");
/// `favicon.svg` at 32 × 32.
const ROOT_FAVICON_PNG: &[u8] = include_bytes!("../assets/favicon-32.png");
/// `favicon.svg` at 16, 32 and 48 px, for the clients that ask for `/favicon.ico`.
const ROOT_FAVICON_ICO: &[u8] = include_bytes!("../assets/favicon.ico");
const MARK_LIGHT: &str = include_str!("../assets/design/b-cloud-arch-mark-light.svg");
const MARK_DARK: &str = include_str!("../assets/design/b-cloud-arch-mark-dark.svg");
/// `b-cloud-arch-tile-light.svg` at 180 × 180, because iOS ignores an SVG touch icon.
const TOUCH_ICON: &[u8] = include_bytes!("../assets/apple-touch-icon.png");

/// Five minutes. The files sit at unversioned addresses, so a longer lifetime would leave
/// browsers pairing a new page with the old stylesheet after a deploy.
const CACHE: &str = "public, max-age=300";

/// The stylesheet: the design system, the server's own rules and, when present, the logo rule.
fn stylesheet() -> &'static str {
    static CSS: LazyLock<String> = LazyLock::new(|| {
        #[cfg_attr(
            not(apple_logo),
            expect(unused_mut, reason = "only the logo rule is appended")
        )]
        let mut css = STYLESHEET.to_owned();
        #[cfg(apple_logo)]
        css.push_str(APPLE_LOGO_CSS);
        css
    });
    &CSS
}

pub(crate) fn routes() -> Router {
    let router = Router::new()
        .route(
            "/static/ibridge.css",
            get(|| async { asset("text/css; charset=utf-8", stylesheet().as_bytes()) }),
        )
        .route(
            "/static/outfit.woff2",
            get(|| async { asset("font/woff2", FONT) }),
        )
        .route(
            "/static/favicon.svg",
            get(|| async { asset("image/svg+xml", FAVICON.as_bytes()) }),
        )
        .route(
            "/static/mark-light.svg",
            get(|| async { asset("image/svg+xml", MARK_LIGHT.as_bytes()) }),
        )
        .route(
            "/static/mark-dark.svg",
            get(|| async { asset("image/svg+xml", MARK_DARK.as_bytes()) }),
        )
        .route(
            "/static/apple-touch-icon.png",
            get(|| async { asset("image/png", TOUCH_ICON) }),
        )
        .route(
            "/favicon.svg",
            get(|| async { asset("image/svg+xml", ROOT_FAVICON.as_bytes()) }),
        )
        .route(
            "/favicon-32.png",
            get(|| async { asset("image/png", ROOT_FAVICON_PNG) }),
        )
        .route(
            "/favicon.ico",
            get(|| async { asset("image/x-icon", ROOT_FAVICON_ICO) }),
        )
        .route(
            "/apple-touch-icon.png",
            get(|| async { asset("image/png", TOUCH_ICON) }),
        );
    #[cfg(apple_logo)]
    let router = router
        .route(
            "/static/apple-logo-white.svg",
            get(|| async { asset("image/svg+xml", APPLE_LOGO_WHITE.as_bytes()) }),
        )
        .route(
            "/static/apple-logo-black.svg",
            get(|| async { asset("image/svg+xml", APPLE_LOGO_BLACK.as_bytes()) }),
        );
    router
}

fn asset(content_type: &'static str, body: &'static [u8]) -> Response {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
            (header::CACHE_CONTROL, HeaderValue::from_static(CACHE)),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        body,
    )
        .into_response()
}
