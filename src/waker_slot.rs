//! A slot holds up to one waker for task wakeup.
//!
//! `sync` version is just [`futures_util::task::AtomicWaker`]; unsync version
//! is a hand-rolled singlethreaded version with similar API.

/// Multithreaded `WakerSlot` based on [`futures_util::task::AtomicWaker`].
pub mod sync {
    crate::cfg_loom! {
        pub use futures_util::task::AtomicWaker as WakerSlot;
    }

    impl crate::AssertMt for WakerSlot {}
}

/// Singlethreaded `WakerSlot`
pub mod unsync {
    use std::{cell::Cell, fmt, task::Waker};

    /// A singlethreaded registry holds up to one waker for task wakeup.
    #[derive(Default)]
    pub struct WakerSlot {
        waker: Cell<Option<Waker>>,
    }

    impl WakerSlot {
        /// Create a new [`WakerSlot`]
        pub const fn new() -> Self {
            Self {
                waker: Cell::new(None),
            }
        }

        /// Register given waker
        #[inline]
        pub fn register(&self, waker: &Waker) {
            let old = self.waker.take();
            let same = old.as_ref().is_some_and(|w| w.will_wake(waker));
            // Restore the slot before clone or drop can re-enter it.
            self.waker.set(old);
            if !same {
                self.waker.set(Some(waker.clone()));
            }
        }

        /// Try to take the stored waker
        pub fn take(&self) -> Option<Waker> {
            self.waker.take()
        }

        /// Wake currently stored waker
        pub fn wake(&self) {
            if let Some(waker) = self.take() {
                waker.wake()
            }
        }
    }

    impl fmt::Debug for WakerSlot {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("WakerSlot").finish_non_exhaustive()
        }
    }
}
