//! Filesystem operations used to walk and read a catalog root.

#[cfg(test)]
pub(crate) use ritornel_audio::platform::folders::{link_file, link_folder, set_listable};
pub use ritornel_audio::platform::{
    Described, Folder, Kind, entry_missing, file_id, met_a_link, open_inside, read_at, refused,
};
