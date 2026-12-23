//! The `discs.*` calls. See [`crate::discs`].

use std::path::Path;
use std::sync::Arc;

use ritornel_contract::{
    DiscCommandParams, DiscCover, DiscCoverParams, DiscDrives, DiscRipParams, DiscsParams,
    ErrorCode, ErrorReason, Id, Receipt, RpcError, SourcesAddParams, hex,
};

use super::calls::in_library;
use super::{Core, Stores};
use crate::discs::{Discs, Place, Refusal, holder};
use crate::session::Session;

/// What the source of the library that rips go in is called.
const ROOT: &str = "Ritornel Rips";

fn refused(refusal: Refusal) -> RpcError {
    match refusal {
        Refusal::NoDrive => RpcError::new(ErrorCode::NotFound, "no such CD drive is attached"),
        Refusal::Busy => RpcError::new(ErrorCode::Conflict, "the drive is busy with a rip")
            .with_reason(ErrorReason::Busy),
        Refusal::AnotherDisc => RpcError::new(
            ErrorCode::Conflict,
            "that disc is not in the drive any more",
        ),
        Refusal::NothingToDo => {
            RpcError::new(ErrorCode::Conflict, "the drive is not in a state for that")
        }
    }
}

impl Core {
    pub(crate) fn discs(&self) -> &Discs {
        &self.discs
    }

    pub(super) fn offers_discs(&self) -> bool {
        true
    }

    fn whole(&self) -> Result<Arc<Self>, RpcError> {
        self.me
            .upgrade()
            .ok_or_else(|| RpcError::new(ErrorCode::Unavailable, "the server is stopping"))
    }

    /// Whether the library has a rip of a disc, by its MusicBrainz disc ID.
    pub(crate) fn has_disc(&self, disc_id: &str) -> bool {
        self.with_library(|_, library| {
            library
                .discs(&DiscsParams { folder: None })
                .is_ok_and(|found| found.discs.iter().any(|disc| disc.disc_id == disc_id))
        })
        .unwrap_or(false)
    }

    pub(super) fn discs_list(&self) -> Result<DiscDrives, RpcError> {
        Ok(Discs::list(&self.whole()?))
    }

    pub(super) fn discs_cover(&self, params: &DiscCoverParams) -> Result<DiscCover, RpcError> {
        let (disc_id, cover) = self
            .discs
            .cover(&params.drive)
            .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "that disc has no cover"))?;
        Ok(DiscCover {
            disc_id,
            mime: cover.mime,
            hex: hex::encode(&cover.bytes),
        })
    }

    pub(super) fn discs_rip(
        &self,
        stores: &Stores,
        session: &Session,
        params: &DiscRipParams,
    ) -> Result<Receipt, RpcError> {
        let into = self.place_for_rips(stores, session)?;
        Discs::rip(
            &self.whole()?,
            params.command_id.into(),
            &params.drive,
            &params.disc_id,
            params.edition.as_deref(),
            into,
        )
        .map_err(refused)?;
        Ok(Receipt::accepted(params.command_id, None))
    }

    pub(super) fn discs_keep(
        &self,
        stores: &Stores,
        session: &Session,
        params: &DiscCommandParams,
    ) -> Result<Receipt, RpcError> {
        let into = self.place_for_rips(stores, session)?;
        Discs::keep(
            &self.whole()?,
            params.command_id.into(),
            &params.drive,
            into,
        )
        .map_err(refused)?;
        Ok(Receipt::accepted(params.command_id, None))
    }

    pub(super) fn discs_stop(&self, params: &DiscCommandParams) -> Result<Receipt, RpcError> {
        self.discs
            .stop(params.command_id.into(), &params.drive)
            .map_err(refused)?;
        Ok(Receipt::accepted(params.command_id, None))
    }

    pub(super) fn discs_eject(&self, params: &DiscCommandParams) -> Result<Receipt, RpcError> {
        self.discs
            .eject(params.command_id.into(), &params.drive)
            .map_err(refused)?
            .map_err(|fault| {
                RpcError::new(
                    ErrorCode::Unavailable,
                    format!("the disc could not be ejected: {fault}"),
                )
            })?;
        Ok(Receipt::done(params.command_id, None))
    }

    /// The folder rips go in, made if it is not there, and the source of the
    /// library that holds it, added if none does.
    fn place_for_rips(&self, stores: &Stores, session: &Session) -> Result<Place, RpcError> {
        // Found out now, and not once the disc has been read.
        let encoder = ritornel_transcode::flac_command().arg("--version").output();
        if !encoder.is_ok_and(|done| done.status.success()) {
            return Err(RpcError::new(
                ErrorCode::Unavailable,
                "Ripping needs the flac encoder, which is not installed here.",
            ));
        }
        let unusable = |why: String| {
            RpcError::new(
                ErrorCode::Unavailable,
                format!("The folder for rips cannot be used: {why}"),
            )
        };
        let folder = self
            .discs
            .folder()
            .ok_or_else(|| unusable("this account has no home folder.".to_owned()))?;
        std::fs::create_dir_all(&folder).map_err(|error| unusable(error.to_string()))?;
        let path = folder
            .to_str()
            .ok_or_else(|| unusable("its name is not text.".to_owned()))?
            .to_owned();
        let find = || -> Result<Option<Place>, RpcError> {
            let sources = self.sources_list(stores, true)?.sources;
            let held = holder(
                &folder,
                sources
                    .iter()
                    .filter_map(|s| Some((s.name.as_str(), Path::new(s.path.as_deref()?)))),
            );
            Ok(sources
                .iter()
                .find(|source| Some(source.name.as_str()) == held)
                .map(|source| Place {
                    folder: folder.clone(),
                    root: source.name.clone(),
                    source: source.source_id.into(),
                }))
        };
        if let Some(place) = find()? {
            return Ok(place);
        }
        let command: Id =
            ritornel_engine::new_id(self.now_ms(), &*self.entropy).map_err(in_library)?;
        self.sources_add(
            stores,
            session,
            &SourcesAddParams {
                command_id: command.into(),
                name: ROOT.to_owned(),
                path,
            },
        )?;
        self.wake_watch();
        find()?.ok_or_else(|| unusable("the library did not take it.".to_owned()))
    }
}
