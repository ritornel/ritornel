//! Reads audio CDs exactly.
//!
//! [`extract::rip`] reads a disc through a [`drive::Drive`] and decides what
//! every sector holds, checking each track against other people's rips
//! ([`accuraterip`], [`ctdb`]) and putting right what the drive could not read
//! from CTDB's parity ([`gf`]). [`write::write`] makes an album of the result.
//! [`lookup`] is all that uses the network.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )
)]

pub mod accuraterip;
pub mod album;
pub mod calibrate;
pub mod cdtext;
pub mod ctdb;
pub mod cue;
pub mod deemphasis;
pub mod drive;
pub mod extract;
pub mod gf;
pub mod hdcd;
pub mod log;
pub mod lookup;
pub mod real;
pub mod replaygain;
pub mod settle;
#[cfg(any(test, feature = "sim"))]
pub mod sim;
pub mod spool;
pub mod subcode;
pub mod toc;
pub mod verify;
pub mod write;
