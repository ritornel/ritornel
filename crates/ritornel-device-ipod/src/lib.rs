//! Stock click-wheel players with a binary music database. See "Stock iPods"
//! in docs/internals/plugins.md.

mod art;
mod catalog;
mod driver;
mod model;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use ritornel_device::DeviceDriver;
use ritornel_device::mounted::Eject;

/// Size and format of covers are properties of a family in the sync planner.
pub fn families(eject: Option<Arc<dyn Eject>>) -> impl Iterator<Item = Arc<dyn DeviceDriver>> {
    model::MODELS
        .iter()
        .map(move |&model| Arc::new(driver::Ipod(eject.clone(), model)) as Arc<dyn DeviceDriver>)
}
