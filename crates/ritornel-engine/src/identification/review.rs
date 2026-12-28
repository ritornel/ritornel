//! Compare candidates across steps only when none of the ordinary gates
//! found a match. Refusals are filtered by each lookup before it adds any.

use std::collections::BTreeMap;

use super::*;

#[derive(Default)]
pub(super) struct Pool(Vec<(&'static str, Candidate, bool)>);

impl Pool {
    pub(super) fn add(
        &mut self,
        step: &'static str,
        releases: impl IntoIterator<Item = Candidate>,
    ) {
        self.0
            .extend(releases.into_iter().map(|of| (step, of, true)));
    }

    pub(super) fn discs(&mut self, search: DiscSearch<'_>) {
        self.0.extend(
            search
                .into_candidates()
                .map(|(of, covered)| ("disc_id", of, covered)),
        );
    }

    pub(super) fn review(
        self,
        evidence: &Evidence,
        policy: &Policy,
        disc_albums: &[BTreeSet<Identifier>],
    ) -> Option<Identified> {
        let album = &evidence.album;
        let limits = policy.limits_by_numbers();
        let disc_hold = |of: &Candidate| {
            format_conflict(evidence, of).or_else(|| disc_conflict(of, disc_albums))
        };
        let mut offers = BTreeMap::new();
        for (step, of, eligible) in &self.0 {
            if !eligible || disc_hold(of).is_some() {
                continue;
            }
            let Some((level, reason)) =
                of.difference(album, &evidence.performers, &evidence.composers, limits)
            else {
                continue;
            };
            let Some(id) = of.album.as_ref().or_else(|| of.id()) else {
                continue;
            };
            let groups = offers.entry(level).or_insert_with(BTreeMap::new);
            let entry = groups.entry(id).or_insert((*step, of, reason));
            if identify::rank(Ok(Fit::Exact), of) < identify::rank(Ok(Fit::Exact), entry.1) {
                *entry = (*step, of, reason);
            }
        }
        if let Some((_, groups)) = offers.pop_first() {
            let mut best: Vec<_> = groups.into_values().collect();
            best.sort_by_key(|(_, of, _)| identify::rank(Ok(Fit::Exact), of));
            let &(step, first, reason) = best.first()?;
            let decision = if best.len() == 1 {
                Decision::Ask(Match {
                    found: first.clone(),
                    fit: Fit::Near,
                    reason: Some(reason),
                    complete: false,
                })
            } else {
                let tied = best
                    .into_iter()
                    .take(identify::MOST_TIED)
                    .map(|(_, of, _)| of.clone());
                Decision::Tie(tied.collect())
            };
            return Some(Identified {
                step: Some(step),
                decision,
            });
        }
        let rejected = self
            .0
            .iter()
            .filter(|(_, of, _)| of.id().is_some())
            .map(|(step, of, _)| {
                (
                    *step,
                    of,
                    of.distance(
                        album,
                        &evidence.performers,
                        &evidence.composers,
                        limits,
                        disc_hold(of),
                    ),
                )
            });
        let (step, of, why) =
            rejected.min_by_key(|(_, of, why)| (why.rank, identify::rank(Ok(Fit::Exact), of)))?;
        let near = Rejected {
            candidate: of.clone().into(),
            delta: why.delta,
        };
        Some(Identified {
            step: Some(step),
            decision: Decision::Nothing(why.misfit, Some(Box::new(near))),
        })
    }
}
