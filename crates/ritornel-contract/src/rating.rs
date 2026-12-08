//! What the listener says of a song: stars, on the recording, so that every
//! appearance of it shows the same. See "Ratings and loves" in
//! docs/internals/schema.md.

use serde::{Deserialize, Serialize};

use crate::Receipt;
use crate::{CommandId, RecordingId};

/// The highest rating: five stars.
pub const MAX_RATING: u32 = 100;

/// The params of `library.setRating`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RatingSetParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The recording.
    pub recording_id: RecordingId,
    /// Its stars, 0 to 100, ten to the half star; `null` takes them away.
    /// It is never left out: a call that forgot it must not clear them.
    #[serde(deserialize_with = "Option::deserialize")]
    #[cfg_attr(test, schemars(required, extend("type" = ["integer", "null"])))]
    pub rating: Option<u32>,
}

/// The result of `library.setRating`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct RatingSet {
    /// The receipt, with the library revision of the write.
    #[serde(flatten)]
    pub receipt: Receipt,
    /// The recording, as it is now: one merged since is named by the one
    /// it was merged into.
    pub recording_id: RecordingId,
    /// Its stars now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<u32>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn taking_the_stars_away_is_a_rating_of_null() {
        let wire = json!({
            "commandId": "command_c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0",
            "recordingId": "recording_7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e",
            "rating": null,
        });
        let params: RatingSetParams = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(params.rating, None);
        assert_eq!(serde_json::to_value(params).unwrap(), wire);
        let mut stars = wire.clone();
        stars["rating"] = json!(40);
        let params: RatingSetParams = serde_json::from_value(stars).unwrap();
        assert_eq!(params.rating, Some(40));
        // A call that forgot the stars never takes them away.
        let mut forgot = wire;
        forgot.as_object_mut().unwrap().remove("rating");
        assert!(serde_json::from_value::<RatingSetParams>(forgot).is_err());
    }
}
