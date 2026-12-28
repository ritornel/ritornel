//! Which picture a release or an artist shows, as SQL that every crate that reads one shares. See
//! "Display and devices" in docs/internals/artwork.md.

/// SQL: whether the art that a release's own files have is small, for the `release` of this
/// alias. It is when its longer side has fewer than 300 pixels, as `OwnArt::of_cover` in
/// `ritornel-domain` has it. Never NULL: it is 0 where there is none or its size is not known.
#[macro_export]
macro_rules! small_own_cover {
    ($release:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM image own WHERE own.id = ",
            $release,
            ".display_image_id AND max(own.width, own.height) < 300)"
        )
    };
}

/// SQL: whether the `artwork_display` row of the second alias goes before the art of the
/// release's own files: a listener said so, or it has a picture and theirs is small.
#[macro_export]
macro_rules! fetched_cover_first {
    ($release:literal, $display:literal) => {
        concat!(
            "(",
            $display,
            ".override_own = 1 OR (",
            $display,
            ".image_id IS NOT NULL AND ",
            $crate::small_own_cover!($release),
            "))"
        )
    };
}

/// SQL: the `image.id` that a release shows, or NULL for none. The aliases are those of
/// `release` and of its row of `artwork_display`, which may be missing.
#[macro_export]
macro_rules! shown_cover {
    ($release:literal, $display:literal) => {
        concat!(
            "CASE WHEN ",
            $crate::fetched_cover_first!($release, $display),
            " THEN ",
            $display,
            ".image_id ELSE coalesce(",
            $release,
            ".display_image_id, ",
            $display,
            ".image_id) END"
        )
    };
}

/// SQL: the `image.id` of the portrait that a picture folder has for the artist of this
/// `artist.id`, or NULL for none: their own, or else that of the first row which is a
/// redirect to them.
#[macro_export]
macro_rules! folder_portrait {
    ($artist:literal) => {
        concat!(
            "coalesce(
               (SELECT image_id FROM artist_image WHERE kind = 'portrait' AND artist_id = ",
            $artist,
            "), (SELECT fp.image_id FROM entity_successor fs
                 CROSS JOIN artist_image fp ON fp.artist_id = fs.entity_id AND fp.kind = 'portrait'
                 WHERE fs.kind = 'artist' AND fs.successor_id = ",
            $artist,
            " ORDER BY fs.entity_id LIMIT 1))"
        )
    };
}
