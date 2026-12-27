//! Media: covers over plain HTTP, and the token that a request which
//! cannot carry a header presents. See "Media" in
//! docs/internals/contract.md.
//!
//! A cover is `GET /v1/images/{imageId}/{size}`, where `imageId` is a row's image
//! ID and `size` is one of [`IMAGE_SIZES`], the buckets the descriptor lists. The
//! answer is a JPEG at most that many pixels on its longer side, sent as
//! immutable: a changed image is a new image ID. A native client presents the
//! credential in an `Authorization` header. A page cannot set one on an
//! `<img>`, so it asks for a [`MediaToken`] over the socket and puts it in
//! the query string:
//!
//! ```text
//! GET /v1/images/<imageId>/256?token=<token>
//! ```
//!
//! The media token opens media routes and no other. It is never the session
//! token and never a ticket, and it stays the same for as long as its
//! session lasts, so that the URLs a page built stay the same too.

use serde::{Deserialize, Serialize};

use crate::SecretString;

/// The name of the query parameter that carries a media token on a media
/// route.
pub const MEDIA_TOKEN_PARAM: &str = "token";

/// The sizes a cover is served at, in pixels on its longer side: what
/// `{size}` in the route may be. A client asks for the smallest that is at
/// least what it draws, so that caches hit. A picture is never scaled up, so the
/// largest is only more than the one before it for a picture that has the pixels,
/// such as an artist's header.
pub const IMAGE_SIZES: &[u32] = &[64, 96, 128, 192, 256, 384, 512, 768, 1024, 2048];

/// The result of `media.token`: what a page puts in the query string of a
/// media URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct MediaToken {
    /// The token. It reads media and nothing else, and works until the
    /// session that asked for it ends.
    pub token: SecretString,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_media_token_is_its_text_and_debug_does_not_print_it() {
        let token = MediaToken {
            token: SecretString::new("SENTINEL_MEDIA_TOKEN"),
        };
        assert_eq!(
            serde_json::to_value(&token).unwrap(),
            json!({ "token": "SENTINEL_MEDIA_TOKEN" })
        );
        assert!(!format!("{token:?}").contains("SENTINEL"));
        assert!(format!("{token:?}").contains("[redacted]"));
    }

    #[test]
    fn the_sizes_run_from_64_to_2048_in_order() {
        assert_eq!(IMAGE_SIZES.first(), Some(&64));
        assert_eq!(IMAGE_SIZES.last(), Some(&2048));
        assert!(IMAGE_SIZES.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
