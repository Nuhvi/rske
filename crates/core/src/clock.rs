//! The clock mode of a [`Core`](crate::Core).
//!
//! A core is either **clocked** or **clockless** for the whole life of its
//! store. The distinction is in the type system: a `Core<Clocked>` takes a
//! caller clock on every Bitcoin header submission, while a `Core<Clockless>`
//! has no clock to give. A clockless store can therefore
//! never be advanced by a clocked core, and a clocked core can never be handed
//! a chain that skipped the future-time check.
//!
//! The mode is recorded in the store on initialization. A later open with the
//! other mode fails with [`Error::ClockModeMismatch`](crate::Error); a store
//! written before the mode was recorded is treated as clocked.

/// The persisted clock mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClockModeKind {
    /// The caller supplies a clock; HDR-08 and the automatic finality advance
    /// run on a header submission.
    Clocked,
    /// No clock; a header submission skips HDR-08 and the automatic finality
    /// advance. The explicit trusted call can still advance the final block.
    Clockless,
}

impl ClockModeKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Clocked => "clocked",
            Self::Clockless => "clockless",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "clocked" => Some(Self::Clocked),
            "clockless" => Some(Self::Clockless),
            _ => None,
        }
    }
}

mod sealed {
    pub trait Sealed {}
}

/// A marker type for the clock mode of a [`Core`](crate::Core).
///
/// This trait is sealed: the only modes are [`Clocked`] and [`Clockless`].
pub trait ClockMode: sealed::Sealed {
    /// The persisted mode this marker names.
    const KIND: ClockModeKind;
}

/// A core that requires a caller clock on every Bitcoin header submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Clocked;

/// A core with no clock: header submissions never run HDR-08 or the automatic
/// finality advance. The explicit trusted call can still advance the final block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Clockless;

impl sealed::Sealed for Clocked {}
impl sealed::Sealed for Clockless {}

impl ClockMode for Clocked {
    const KIND: ClockModeKind = ClockModeKind::Clocked;
}

impl ClockMode for Clockless {
    const KIND: ClockModeKind = ClockModeKind::Clockless;
}

#[cfg(test)]
mod tests {
    use std::marker::PhantomData;
    use std::path::PathBuf;

    use bitcoin::Network;
    use bitcoin::blockdata::constants::genesis_block;

    use super::{ClockModeKind, Clocked, Clockless};
    use crate::store::Store;
    use crate::{Config, Core, Error};

    fn temp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "rsk-core-clock-mode-{}-{tag}.redb",
            std::process::id()
        ))
    }

    #[test]
    fn a_clocked_store_refuses_a_clockless_open() {
        let path = temp_path("clocked");
        let _ = std::fs::remove_file(&path);
        let core = Core::<Clocked>::open(&path, Network::Regtest).expect("clocked open");
        drop(core);

        let err = match Core::<Clockless>::open_clockless(&path, Network::Regtest) {
            Ok(_) => panic!("a clockless open of a clocked store must fail"),
            Err(err) => err,
        };
        assert!(
            matches!(
                err,
                Error::ClockModeMismatch {
                    stored: ClockModeKind::Clocked,
                    opened: ClockModeKind::Clockless,
                }
            ),
            "got {err:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_clockless_store_refuses_a_clocked_open() {
        let path = temp_path("clockless");
        let _ = std::fs::remove_file(&path);
        let core =
            Core::<Clockless>::open_clockless(&path, Network::Regtest).expect("clockless open");
        drop(core);

        let err = match Core::<Clocked>::open(&path, Network::Regtest) {
            Ok(_) => panic!("a clocked open of a clockless store must fail"),
            Err(err) => err,
        };
        assert!(
            matches!(
                err,
                Error::ClockModeMismatch {
                    stored: ClockModeKind::Clockless,
                    opened: ClockModeKind::Clocked,
                }
            ),
            "got {err:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// A store written before the mode key existed is treated as clocked, so a
    /// clockless handle cannot claim it.
    #[test]
    fn a_legacy_store_defaults_to_clocked() {
        let genesis = genesis_block(Network::Regtest).header;
        let config = Config::in_memory(Network::Regtest).with_checkpoints(&[(0, genesis)]);
        let store = Store::in_memory().expect("in-memory store");
        {
            let txn = store.write().expect("write");
            txn.put_checkpoints(&[(0, genesis)]).expect("checkpoints");
            txn.set_network(Network::Regtest).expect("network");
            // Deliberately no `set_clock_mode`: this is a store from before the
            // key existed.
            txn.commit().expect("commit");
        }
        let core = Core::<Clockless> {
            store,
            config,
            mode: PhantomData,
        };
        let err = core.initialize_with_checkpoints().unwrap_err();
        assert!(
            matches!(
                err,
                Error::ClockModeMismatch {
                    stored: ClockModeKind::Clocked,
                    opened: ClockModeKind::Clockless,
                }
            ),
            "got {err:?}"
        );
    }
}
