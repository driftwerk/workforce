//! The phones paired with this hub's Desk.

mod owned;

pub use owned::lifecycle_phones;
#[cfg(test)]
pub(crate) use owned::LifecyclePhones;
